//! A D-Bus client for calls that take strings and numbers, and return a number
//! or a file descriptor.
//!
//! <https://dbus.freedesktop.org/doc/dbus-specification.html>

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags, recvmsg, send};
use std::{
    env, fmt,
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStringExt,
            net::{SocketAddr, UnixStream},
        },
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(2);
/// Larger than any message the bus has a reason to send here.
const MAX_MESSAGE: usize = 1 << 20;

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const PATH: u8 = 1;
const INTERFACE: u8 = 2;
const MEMBER: u8 = 3;
const ERROR_NAME: u8 = 4;
const REPLY_SERIAL: u8 = 5;
const DESTINATION: u8 = 6;
const SIGNATURE: u8 = 8;

/// Integers use the byte order that each message declares.
const BYTE_ORDER: u8 = if cfg!(target_endian = "little") {
    b'l'
} else {
    b'B'
};

#[derive(Debug)]
pub(crate) enum Error {
    /// An error reply.
    Reply {
        name: String,
        message: String,
    },
    Io(io::Error),
}

impl Error {
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Reply { name, .. } => Some(name),
            Self::Io(_) => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reply { name, message } if message.is_empty() => formatter.write_str(name),
            Self::Reply { message, .. } => formatter.write_str(message),
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Arg<'a> {
    Text(&'a str),
    Number(u32),
}

pub(crate) struct Call<'a> {
    pub(crate) service: &'a str,
    pub(crate) path: &'a str,
    pub(crate) interface: &'a str,
    pub(crate) method: &'a str,
    /// Whether the bus may start the service.
    pub(crate) start: bool,
}

/// A private connection. The bus drops what it holds when it closes.
pub(crate) struct Connection {
    socket: UnixStream,
    serial: u32,
}

pub(crate) struct Reply {
    body: Vec<u8>,
    files: Vec<OwnedFd>,
}

impl Reply {
    /// The only value of a reply that returns one number.
    pub(crate) fn number(&self) -> io::Result<u32> {
        Reader::new(&self.body).number()
    }

    /// The only value of a reply that returns one file descriptor.
    pub(crate) fn file(mut self) -> io::Result<OwnedFd> {
        let index = self.number()? as usize;
        if index >= self.files.len() {
            return Err(malformed());
        }
        Ok(self.files.swap_remove(index))
    }
}

impl Connection {
    pub(crate) fn system() -> Result<Self, Error> {
        let address = env::var_os("DBUS_SYSTEM_BUS_ADDRESS").map_or_else(
            || {
                b"unix:path=/run/dbus/system_bus_socket;unix:path=/var/run/dbus/system_bus_socket"
                    .to_vec()
            },
            OsStringExt::into_vec,
        );
        Self::open(&address)
    }

    pub(crate) fn session() -> Result<Self, Error> {
        let address = match env::var_os("DBUS_SESSION_BUS_ADDRESS") {
            Some(address) => address.into_vec(),
            None => {
                let directory = env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
                    crate::failure(io::ErrorKind::NotFound, "no session bus address is set")
                })?;
                let mut address = b"unix:path=".to_vec();
                address.extend(escape(&directory.into_vec()));
                address.extend(b"/bus");
                address
            }
        };
        Self::open(&address)
    }

    /// Connect to the first address in the list that works.
    fn open(addresses: &[u8]) -> Result<Self, Error> {
        let mut failure = crate::failure(
            io::ErrorKind::Unsupported,
            "the bus address is not a Unix socket",
        );
        for address in addresses.split(|&byte| byte == b';') {
            let Some(address) = socket_address(address) else {
                continue;
            };
            match address.and_then(|address| UnixStream::connect_addr(&address)) {
                Ok(socket) => return Self::start(socket),
                Err(error) => failure = error,
            }
        }
        Err(failure.into())
    }

    fn start(socket: UnixStream) -> Result<Self, Error> {
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let mut connection = Self { socket, serial: 0 };
        let mut hello = String::from("\0AUTH EXTERNAL ");
        for digit in rustix::process::geteuid().as_raw().to_string().bytes() {
            let _ = fmt::Write::write_fmt(&mut hello, format_args!("{digit:02x}"));
        }
        hello.push_str("\r\n");
        connection.authenticate(&hello, b"OK ")?;
        connection.authenticate("NEGOTIATE_UNIX_FD\r\n", b"AGREE_UNIX_FD")?;
        connection.send(b"BEGIN\r\n")?;
        let hello = Call {
            service: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            method: "Hello",
            start: true,
        };
        connection.call(&hello, &[])?;
        Ok(connection)
    }

    fn authenticate(&mut self, command: &str, expected: &[u8]) -> io::Result<()> {
        self.send(command.as_bytes())?;
        let mut line = Vec::new();
        // The server sends nothing after a line until the next command.
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            self.receive(&mut byte, &mut Vec::new())?;
            line.push(byte[0]);
            if line.len() > 1024 {
                return Err(malformed());
            }
        }
        if !line.starts_with(expected) {
            return Err(crate::failure(
                io::ErrorKind::PermissionDenied,
                "the bus refused the connection",
            ));
        }
        Ok(())
    }

    /// Call a method and wait for its reply.
    pub(crate) fn call(&mut self, call: &Call<'_>, args: &[Arg<'_>]) -> Result<Reply, Error> {
        let serial = self.write(call, args, false)?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(reply) = self.read(serial)? {
                return reply;
            }
            // Signals can arrive first.
            if Instant::now() >= deadline {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
        }
    }

    /// Call a method without waiting for it.
    pub(crate) fn notify(&mut self, call: &Call<'_>) -> io::Result<()> {
        self.write(call, &[], true).map(drop)
    }

    fn write(&mut self, call: &Call<'_>, args: &[Arg<'_>], no_reply: bool) -> io::Result<u32> {
        self.serial += 1;
        self.send(&message(call, args, no_reply, self.serial))?;
        Ok(self.serial)
    }

    /// Read one message. Return its result if it replies to the call.
    fn read(&mut self, serial: u32) -> io::Result<Option<Result<Reply, Error>>> {
        let mut files = Vec::new();
        let mut start = [0; 16];
        self.receive(&mut start, &mut files)?;
        if start[0] != BYTE_ORDER {
            return Err(malformed());
        }
        let length = |at: usize| {
            let bytes = start[at..at + 4].try_into().unwrap_or_default();
            u32::from_ne_bytes(bytes) as usize
        };
        let (body, fields) = (length(4), length(12));
        if body > MAX_MESSAGE || fields > MAX_MESSAGE {
            return Err(malformed());
        }
        let mut rest = vec![0; fields.next_multiple_of(8) + body];
        self.receive(&mut rest, &mut files)?;
        let body = rest.split_off(fields.next_multiple_of(8));
        rest.truncate(fields);

        let mut reader = Reader::new(&rest);
        let (mut replies, mut name, mut has_text) = (false, String::new(), false);
        while !reader.is_empty() {
            reader.align(8)?;
            let field = reader.byte()?;
            let signature = reader.signature()?;
            match signature {
                b"s" | b"o" => {
                    let value = reader.text()?;
                    if field == ERROR_NAME {
                        name = value;
                    }
                }
                b"u" => {
                    let value = reader.number()?;
                    replies |= field == REPLY_SERIAL && value == serial;
                }
                b"g" => {
                    let value = reader.signature()?;
                    has_text |= field == SIGNATURE && value.starts_with(b"s");
                }
                _ => return Err(malformed()),
            }
        }
        Ok(match start[1] {
            METHOD_RETURN if replies => Some(Ok(Reply { body, files })),
            ERROR if replies => {
                let message = if has_text {
                    Reader::new(&body).text()?
                } else {
                    String::new()
                };
                Some(Err(Error::Reply { name, message }))
            }
            _ => None,
        })
    }

    fn send(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match send(&self.socket, bytes, SendFlags::NOSIGNAL) {
                Ok(sent) => bytes = &bytes[sent..],
                Err(rustix::io::Errno::INTR) => (),
                Err(error) => return Err(timed_out(error)),
            }
        }
        Ok(())
    }

    /// Fill the buffer, and collect the files that arrive with it.
    fn receive(&self, mut bytes: &mut [u8], files: &mut Vec<OwnedFd>) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let received = match recvmsg(
                &self.socket,
                &mut [IoSliceMut::new(bytes)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            ) {
                Ok(received) => received.bytes,
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(timed_out(error)),
            };
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(received) = message {
                    files.extend(received);
                }
            }
            if received == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            bytes = &mut bytes[received..];
        }
        Ok(())
    }
}

fn malformed() -> io::Error {
    crate::failure(io::ErrorKind::InvalidData, "malformed bus message")
}

fn timed_out(error: rustix::io::Errno) -> io::Error {
    if error == rustix::io::Errno::AGAIN {
        return crate::failure(io::ErrorKind::TimedOut, "the bus did not answer");
    }
    error.into()
}

/// Returns `None` for other transports.
fn socket_address(address: &[u8]) -> Option<io::Result<SocketAddr>> {
    let options = address.strip_prefix(b"unix:")?;
    options.split(|&byte| byte == b',').find_map(|option| {
        if let Some(path) = option.strip_prefix(b"path=") {
            let path = std::ffi::OsString::from_vec(unescape(path));
            Some(SocketAddr::from_pathname(path))
        } else {
            let name = option.strip_prefix(b"abstract=")?;
            Some(SocketAddr::from_abstract_name(unescape(name)))
        }
    })
}

/// Addresses write other bytes as `%` and two hexadecimal digits.
fn escape(text: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(text.len());
    for &byte in text {
        if byte.is_ascii_alphanumeric() || b"-_/.\\*".contains(&byte) {
            escaped.push(byte);
        } else {
            escaped.extend(format!("%{byte:02x}").into_bytes());
        }
    }
    escaped
}

fn unescape(text: &[u8]) -> Vec<u8> {
    let digit = |index: usize| {
        let digit = char::from(*text.get(index)?).to_digit(16)?;
        u8::try_from(digit).ok()
    };
    let mut plain = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text[index] == b'%'
            && let (Some(high), Some(low)) = (digit(index + 1), digit(index + 2))
        {
            plain.push(high << 4 | low);
            index += 3;
        } else {
            plain.push(text[index]);
            index += 1;
        }
    }
    plain
}

fn message(call: &Call<'_>, args: &[Arg<'_>], no_reply: bool, serial: u32) -> Vec<u8> {
    let mut body = Vec::new();
    let mut signature = String::new();
    for arg in args {
        match arg {
            Arg::Text(text) => {
                signature.push('s');
                put_text(&mut body, text);
            }
            Arg::Number(number) => {
                signature.push('u');
                put_number(&mut body, *number);
            }
        }
    }
    let flags = u8::from(no_reply) | u8::from(!call.start) << 1;
    let mut message = vec![BYTE_ORDER, METHOD_CALL, flags, 1];
    put_number(&mut message, body.len() as u32);
    put_number(&mut message, serial);
    let mut fields = Vec::new();
    for (field, kind, value) in [
        (PATH, b'o', call.path),
        (INTERFACE, b's', call.interface),
        (MEMBER, b's', call.method),
        (DESTINATION, b's', call.service),
    ] {
        pad(&mut fields, 8);
        fields.extend([field, 1, kind, 0]);
        put_text(&mut fields, value);
    }
    if !signature.is_empty() {
        pad(&mut fields, 8);
        fields.extend([SIGNATURE, 1, b'g', 0, signature.len() as u8]);
        fields.extend(signature.bytes());
        fields.push(0);
    }
    put_number(&mut message, fields.len() as u32);
    message.extend(fields);
    pad(&mut message, 8);
    message.extend(body);
    message
}

fn pad(bytes: &mut Vec<u8>, alignment: usize) {
    bytes.resize(bytes.len().next_multiple_of(alignment), 0);
}

fn put_number(bytes: &mut Vec<u8>, number: u32) {
    pad(bytes, 4);
    bytes.extend(number.to_ne_bytes());
}

fn put_text(bytes: &mut Vec<u8>, text: &str) {
    put_number(bytes, text.len() as u32);
    bytes.extend(text.bytes());
    bytes.push(0);
}

/// Reads values from bytes that start at a multiple of eight in their message.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position >= self.bytes.len()
    }

    fn align(&mut self, alignment: usize) -> io::Result<()> {
        let padding = self.position.next_multiple_of(alignment) - self.position;
        self.take(padding).map(drop)
    }

    fn take(&mut self, length: usize) -> io::Result<&'a [u8]> {
        let end = self.position.checked_add(length).ok_or_else(malformed)?;
        let taken = self.bytes.get(self.position..end).ok_or_else(malformed)?;
        self.position = end;
        Ok(taken)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> io::Result<u32> {
        self.align(4)?;
        let bytes = self.take(4)?.try_into().map_err(|_| malformed())?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn text(&mut self) -> io::Result<String> {
        let length = self.number()? as usize;
        let text = self.take(length)?;
        self.take(1)?;
        String::from_utf8(text.to_vec()).map_err(|_| malformed())
    }

    fn signature(&mut self) -> io::Result<&'a [u8]> {
        let length = usize::from(self.byte()?);
        let signature = self.take(length)?;
        self.take(1)?;
        Ok(signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bus_addresses() {
        let path = |address: &[u8]| {
            let address = socket_address(address).unwrap().unwrap();
            address.as_pathname().unwrap().to_owned()
        };
        assert_eq!(path(b"unix:path=/run/a%20b,guid=12"), *"/run/a b");
        assert_eq!(path(b"unix:guid=12,path=/run/bus"), *"/run/bus");
        let name = socket_address(b"unix:abstract=/tmp/dbus-x,guid=1");
        let name = name.unwrap().unwrap();
        assert_eq!(name.as_abstract_name(), Some(&b"/tmp/dbus-x"[..]));
        assert!(socket_address(b"tcp:host=localhost").is_none());
        assert!(socket_address(b"unix:tmpdir=/tmp").is_none());
        assert_eq!(unescape(&escape(b"/a b%,;=\xff")), b"/a b%,;=\xff");
        assert_eq!(unescape(b"100%"), b"100%");
    }

    #[test]
    fn gives_up_on_a_bus_that_does_not_answer() {
        let (socket, _silent) = UnixStream::pair().unwrap();
        match Connection::start(socket) {
            Err(Error::Io(error)) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
            _ => panic!("the connection did not time out"),
        }
        let (socket, closed) = UnixStream::pair().unwrap();
        drop(closed);
        assert!(Connection::start(socket).is_err());
    }

    #[test]
    fn rejects_truncated_values() {
        assert!(Reader::new(&[4, 0, 0]).number().is_err());
        let text = |length: u32, rest: &[u8]| {
            let bytes = [&length.to_ne_bytes(), rest].concat();
            Reader::new(&bytes).text()
        };
        assert_eq!(text(2, b"hi\0").unwrap(), "hi");
        assert!(text(2, b"hi").is_err());
        assert!(text(u32::MAX, b"hi\0").is_err());
        assert!(text(1, b"\xff\0").is_err());
        assert!(Reader::new(&[200, b's']).signature().is_err());
    }
}
