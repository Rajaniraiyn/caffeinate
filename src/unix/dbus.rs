use super::bus::{Arg, Call, Connection, Error};
use crate::Request;
use std::{io, os::fd::OwnedFd};

const APP: &str = "caffeinate";
const REASON: &str = "Prevent idle sleep";

pub(crate) struct Power {
    _system: Option<OwnedFd>,
    display: Option<Connection>,
    keep_display: bool,
}

impl Power {
    pub(crate) fn start(options: &Request) -> io::Result<Self> {
        let system = if options.system {
            Some(inhibit_system("sleep:idle")?)
        } else if options.keep_idle() {
            Some(inhibit_system("sleep")?)
        } else {
            None
        };
        let display = (options.display || options.user_active)
            .then(|| inhibit_display(options.user_active))
            .transpose()?;
        Ok(Self {
            _system: system,
            display,
            keep_display: options.display,
        })
    }

    pub(crate) fn end_activity(&mut self) {
        if !self.keep_display {
            self.display = None;
        }
    }
}

fn inhibit_system(what: &str) -> io::Result<OwnedFd> {
    let mut connection =
        Connection::system().map_err(|error| bus_error(error, "connecting to the system bus"))?;
    request_system(&mut connection, what)
        .map_err(|error| bus_error(error, "requesting a sleep inhibitor"))
}

fn request_system(connection: &mut Connection, what: &str) -> Result<OwnedFd, Error> {
    let mut call = |service, path, interface| {
        let call = Call {
            service,
            path,
            interface,
            method: "Inhibit",
            start: true,
        };
        let reply = connection.call(&call, &[what, APP, REASON, "block"].map(Arg::Text))?;
        Ok(reply.file()?)
    };
    match call(
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    ) {
        Err(error) if missing_endpoint(&error) => call(
            "org.freedesktop.ConsoleKit",
            "/org/freedesktop/ConsoleKit/Manager",
            "org.freedesktop.ConsoleKit.Manager",
        ),
        result => result,
    }
}

fn missing_endpoint(error: &Error) -> bool {
    matches!(
        error.name(),
        Some(
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
        )
    )
}

fn bus_error(error: Error, operation: &str) -> io::Error {
    use io::ErrorKind::{Other, PermissionDenied, TimedOut, Unsupported};
    let kind = match error.name() {
        Some(
            "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.DBus.Error.AuthFailed"
            | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired",
        ) => PermissionDenied,
        Some(
            "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut",
        ) => TimedOut,
        _ if missing_endpoint(&error) => Unsupported,
        _ => match &error {
            Error::Io(error) => error.kind(),
            Error::Reply { .. } => Other,
        },
    };
    crate::failure(kind, format!("{operation}: {error}"))
}

const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
const GNOME: &str = "org.gnome.SessionManager";
const XFCE: &str = "org.xfce.ScreenSaver";
const MATE: &str = "org.mate.ScreenSaver";

fn inhibit_display(wake_display: bool) -> io::Result<Connection> {
    let mut connection = Connection::session()
        .map_err(|error| bus_error(error, "connecting to the desktop session"))?;
    for (name, path) in [
        (XFCE, "/org/xfce/ScreenSaver"),
        (MATE, "/org/mate/ScreenSaver"),
        (SCREENSAVER, "/org/freedesktop/ScreenSaver"),
        (SCREENSAVER, "/ScreenSaver"),
        (GNOME, "/org/gnome/SessionManager"),
    ] {
        let inhibit = Call {
            service: name,
            path,
            interface: name,
            method: "Inhibit",
            // Use private desktop interfaces only when their service is already running.
            start: !matches!(name, XFCE | MATE),
        };
        let idle = [APP, REASON].map(Arg::Text);
        let gnome = [
            Arg::Text(APP),
            Arg::Number(0),
            Arg::Text(REASON),
            Arg::Number(8),
        ];
        let args = if name == GNOME { &gnome[..] } else { &idle[..] };
        let result = connection
            .call(&inhibit, args)
            .and_then(|reply| Ok(reply.number()?));
        match result {
            Ok(_) => {
                if wake_display && name != GNOME {
                    let _ = connection.notify(&Call {
                        method: "SimulateUserActivity",
                        start: false,
                        ..inhibit
                    });
                }
                // The inhibitor belongs to this private bus connection. Closing
                // it releases the request without a second synchronous call.
                return Ok(connection);
            }
            Err(error) if missing_endpoint(&error) => (),
            Err(error) => return Err(bus_error(error, name)),
        }
    }
    Err(crate::failure(
        io::ErrorKind::Unsupported,
        "no desktop idle-inhibit service responded",
    ))
}

#[cfg(all(test, target_env = "gnu"))]
mod tests {
    // The reference implementation plays the services.
    use super::{Connection as Client, *};
    use dbus::blocking::Connection;
    use dbus::channel::{MatchingReceiver, Sender};
    use dbus::message::MatchRule;
    use std::{
        io::Read,
        os::unix::net::UnixStream,
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    const BUS_TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn access_denied_is_not_a_missing_endpoint() {
        let error = Error::Reply {
            name: "org.freedesktop.DBus.Error.AccessDenied".into(),
            message: "denied".into(),
        };
        assert!(!missing_endpoint(&error));
        assert_eq!(
            bus_error(error, "sleep").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    #[ignore = "requires a private D-Bus session"]
    fn screen_saver_releases_on_disconnect_and_preserves_child_stdin() {
        for (name, path) in [
            ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver"),
            ("org.mate.ScreenSaver", "/org/mate/ScreenSaver"),
        ] {
            let (ready, started) = mpsc::channel();
            let (record, calls) = mpsc::channel();
            let (finished, stop) = mpsc::channel();
            let server = thread::spawn(move || {
                let connection = Connection::new_session().unwrap();
                connection.request_name(name, false, false, true).unwrap();
                let rule = MatchRule::new_method_call()
                    .with_interface(name)
                    .with_path(path);
                connection.start_receive(
                    rule,
                    Box::new(move |message, connection| {
                        let method = message.member().unwrap().to_string();
                        match method.as_str() {
                            "Inhibit" => {
                                connection
                                    .send(message.method_return().append1(17u32))
                                    .unwrap();
                            }
                            "SimulateUserActivity" => {
                                assert!(message.get_no_reply());
                            }
                            _ => panic!("unexpected method {method}"),
                        }
                        record
                            .send((method, message.sender().unwrap().to_string()))
                            .unwrap();
                        true
                    }),
                );
                ready.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while stop.try_recv().is_err() && Instant::now() < deadline {
                    connection.process(Duration::from_millis(20)).unwrap();
                }
            });
            started.recv_timeout(BUS_TIMEOUT).unwrap();
            let lock = inhibit_display(true).unwrap();
            let (method, client) = calls.recv_timeout(BUS_TIMEOUT).unwrap();
            assert_eq!(method, "Inhibit");
            let (method, _) = calls.recv_timeout(BUS_TIMEOUT).unwrap();
            assert_eq!(method, "SimulateUserActivity");
            let observer = Connection::new_session().unwrap();
            let bus =
                observer.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", BUS_TIMEOUT);
            let connected = || {
                bus.method_call::<(bool,), _, _, _>(
                    "org.freedesktop.DBus",
                    "NameHasOwner",
                    (client.as_str(),),
                )
                .unwrap()
                .0
            };
            assert!(connected());
            drop(lock);
            let deadline = Instant::now() + BUS_TIMEOUT;
            while connected() {
                assert!(
                    Instant::now() < deadline,
                    "the inhibitor's bus connection stayed open"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let mut child = Command::new("/bin/sh")
                .args(["-c", "sleep 0.1; exit 37"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            Request {
                display: true,
                ..Request::default()
            }
            .acquire()
            .unwrap()
            .wait_for_child(&mut child)
            .unwrap();
            assert!(child.stdin.is_some());
            assert_eq!(child.wait().unwrap().code(), Some(37));
            assert_eq!(calls.recv_timeout(BUS_TIMEOUT).unwrap().0, "Inhibit");
            finished.send(()).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    #[ignore = "requires a private D-Bus session"]
    fn consolekit_returns_an_owned_system_inhibitor() {
        let (mut observer, lock) = UnixStream::pair().unwrap();
        observer.set_read_timeout(Some(BUS_TIMEOUT)).unwrap();
        let (ready, started) = mpsc::channel();
        let worker = thread::spawn(move || {
            let server = Connection::new_session().unwrap();
            server
                .request_name("org.freedesktop.ConsoleKit", false, false, true)
                .unwrap();
            let (sent, done) = mpsc::channel();
            let mut lock = Some(OwnedFd::from(lock));
            server.start_receive(
                MatchRule::new_method_call()
                    .with_interface("org.freedesktop.ConsoleKit.Manager")
                    .with_path("/org/freedesktop/ConsoleKit/Manager"),
                Box::new(move |request, server| {
                    assert_eq!(request.member().unwrap().to_string(), "Inhibit");
                    assert_eq!(
                        request.read4::<&str, &str, &str, &str>().unwrap(),
                        ("sleep:idle", APP, REASON, "block")
                    );
                    server
                        .send(request.method_return().append1(lock.take().unwrap()))
                        .unwrap();
                    sent.send(()).unwrap();
                    true
                }),
            );
            ready.send(()).unwrap();
            let deadline = Instant::now() + BUS_TIMEOUT;
            while done.try_recv().is_err() {
                assert!(
                    Instant::now() < deadline,
                    "no ConsoleKit inhibitor requested"
                );
                server.process(Duration::from_millis(20)).unwrap();
            }
            server.channel().flush();
        });
        started.recv_timeout(BUS_TIMEOUT).unwrap();
        let request = request_system(&mut Client::session().unwrap(), "sleep:idle").unwrap();
        worker.join().unwrap();
        drop(request);
        assert_eq!(observer.read(&mut [0]).unwrap(), 0);
    }
}
