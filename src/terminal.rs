//! Tells the terminal what caffeinate is doing and how to bring it back.
//!
//! - Program Status Protocol, OSC 7501:
//!   <https://www.superlogical.com/rex/docs/build/program-status>
//! - Program Resume Protocol, OSC 7577:
//!   <https://www.superlogical.com/rex/docs/build/program-resume>
//!
//! Both are hints. Nothing is written unless standard error is the terminal
//! and caffeinate is in its foreground, and a failed write is ignored.

use crate::cli::Options;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fmt::Write as _,
    io::{self, IsTerminal, Write as _},
    sync::OnceLock,
    time::UNIX_EPOCH,
};

/// The secret a terminal shares to authenticate resume commands. Never write it out.
pub const TOKEN: &str = "OSC7577_TOKEN";

static REPORT: OnceLock<Report> = OnceLock::new();

struct Report {
    /// What caffeinate is doing, unless a command owns the terminal's status.
    message: Option<String>,
    resume: Option<Resume>,
}

struct Resume {
    token: String,
    keys: String,
}

#[derive(Clone, Copy)]
pub enum State {
    Working,
    Done,
    Error,
    /// The user interrupted caffeinate.
    Idle,
}

/// Report a request that runs no command.
pub fn announce(options: &Options) {
    let mut message = String::from(if options.display {
        "Keeping the display on"
    } else {
        "Keeping the computer awake"
    });
    if let Some(pid) = options.wait {
        let _ = write!(message, " until process {pid} exits");
    }
    // Another process may have this ID by the time the terminal restarts.
    let resume = if options.wait.is_none() {
        Resume::new(options, &[])
    } else {
        None
    };
    let report = Report {
        message: Some(message),
        resume,
    };
    if io::stderr().is_terminal() && REPORT.set(report).is_ok() {
        send(State::Working);
        watch_interrupts();
    }
}

/// Report how to run a command again. The command reports its own status.
pub fn announce_command(options: &Options, command: &[OsString]) -> bool {
    if !io::stderr().is_terminal() {
        return false;
    }
    let resume = Resume::new(options, command);
    let reported = resume.is_some();
    if reported {
        let _ = REPORT.set(Report {
            message: None,
            resume,
        });
        send(State::Working);
    }
    reported
}

/// Report that the request ended and should not come back.
pub fn finish(state: State) {
    send(state);
}

/// Withdraw the resume command of a command that ended.
pub fn forget_command() {
    send(State::Done);
}

fn send(state: State) {
    if let Some(report) = REPORT.get() {
        let _ = write(&report.sequence(state));
    }
}

impl Report {
    fn sequence(&self, state: State) -> String {
        let mut text = String::new();
        if let Some(message) = self.message.as_deref().filter(|_| accepts_status()) {
            let name = match state {
                State::Working => "working",
                State::Done => "done",
                State::Error => "error",
                State::Idle => "idle",
            };
            let _ = write!(text, "\x1b]7501;state={name}:app=caffeinate");
            if matches!(state, State::Working) {
                let _ = write!(text, ":msg={}", base64(message.as_bytes()));
            }
            text.push_str("\x1b\\");
        }
        if let Some(resume) = &self.resume {
            let keys = match state {
                State::Working => &resume.keys,
                _ => "clear=1",
            };
            let time = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
            text.push_str(&resume_sequence(
                std::process::id(),
                time,
                keys,
                &resume.token,
            ));
        }
        text
    }
}

impl Resume {
    /// Returns `None` if the terminal does not support resuming, or if the
    /// protocol cannot carry the command.
    fn new(options: &Options, command: &[OsString]) -> Option<Self> {
        let token = std::env::var(TOKEN)
            .ok()
            .filter(|token| !token.is_empty())?;
        // A bare name could find another program, such as the caffeinate that
        // comes with macOS.
        let mut argv = vec![
            std::env::current_exe().ok()?.into_os_string(),
            "--resume".into(),
            options.save().to_string().into(),
        ];
        let mut directory = None;
        if !command.is_empty() {
            argv.push("--".into());
            argv.extend_from_slice(command);
            directory = Some(std::env::current_dir().ok()?.into_os_string());
        }
        Some(Self {
            token,
            keys: resume_keys(&argv, directory.as_ref())?,
        })
    }
}

fn resume_keys(argv: &[OsString], directory: Option<&OsString>) -> Option<String> {
    let encode = |value: &OsString| {
        let text = value.to_str()?;
        (!text.contains(char::is_control)).then(|| base64(text.as_bytes()))
    };
    let argv: Vec<_> = argv.iter().map(encode).collect::<Option<_>>()?;
    let mut keys = format!("argv={}", argv.join(","));
    if let Some(directory) = directory {
        let _ = write!(keys, ":cwd={}", encode(directory)?);
    }
    Some(keys)
}

fn resume_sequence(pid: u32, time: u64, keys: &str, token: &str) -> String {
    let body = format!("pid={pid}:time={time}:{keys}");
    let mut sequence = format!("\x1b]7577;{body}:mac=");
    for byte in Sha256::digest(format!("{body}:{token}")) {
        let _ = write!(sequence, "{byte:02x}");
    }
    sequence.push_str("\x1b\\");
    sequence
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .chain([&0, &0])
            .take(3)
            .fold(0, |group, &byte| group << 8 | usize::from(byte));
        for index in 0..4 {
            text.push(if index <= chunk.len() {
                char::from(DIGITS[group >> (18 - 6 * index) & 63])
            } else {
                '='
            });
        }
    }
    text
}

/// Terminals skip sequences they do not know. These two may print them.
fn accepts_status() -> bool {
    match std::env::var_os("TERM") {
        Some(term) => term != "dumb" && term != "linux",
        None => cfg!(windows),
    }
}

#[cfg(unix)]
fn write(text: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    // A background job would replace the reports of the shell's other jobs.
    if rustix::termios::tcgetpgrp(&stderr)? == rustix::process::getpgrp() {
        stderr.write_all(text.as_bytes())?;
    }
    Ok(())
}

#[cfg(windows)]
fn write(text: &str) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, SetConsoleMode,
    };

    let mut stderr = io::stderr().lock();
    let console = stderr.as_raw_handle();
    let mut mode = 0;
    if unsafe { GetConsoleMode(console, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // Without this mode the console prints the sequence as text.
    let sequences = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    if sequences != mode && unsafe { SetConsoleMode(console, sequences) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = stderr.write_all(text.as_bytes());
    if sequences != mode {
        unsafe { SetConsoleMode(console, mode) };
    }
    result
}

/// Withdraw the report when the user interrupts caffeinate, but not when the
/// terminal closes, which is when the terminal needs it.
#[cfg(unix)]
fn watch_interrupts() {
    use signal_hook::{
        consts::{SIGCONT, SIGINT, SIGQUIT},
        iterator::Signals,
        low_level::emulate_default_handler,
    };

    let mut signals = vec![SIGCONT];
    // Scripts start background jobs with these signals ignored. Keep it that way.
    signals.extend([SIGINT, SIGQUIT].into_iter().filter(|&signal| {
        let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: A null action only reads the current one into `action`.
        unsafe {
            libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == 0
                && action.assume_init().sa_sigaction != libc::SIG_IGN
        }
    }));
    let Ok(mut signals) = Signals::new(signals) else {
        return;
    };
    std::thread::spawn(move || {
        for signal in signals.forever() {
            if signal == SIGCONT {
                send(State::Working);
            } else {
                send(State::Idle);
                let _ = emulate_default_handler(signal);
            }
        }
    });
}

#[cfg(windows)]
fn watch_interrupts() {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn interrupted(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            send(State::Idle);
        }
        // The default handler still ends the process.
        0
    }
    unsafe { SetConsoleCtrlHandler(Some(interrupted), 1) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    #[test]
    fn matches_the_published_resume_reports() {
        let words = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        let nvim = words(&[
            "nvim",
            "-S",
            "/home/user/.local/state/nvim/sessions/8f2c1d.vim",
        ]);
        let directory = "/home/user/src/project".into();
        for (keys, mac) in [
            (
                resume_keys(&nvim, None).unwrap(),
                "9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b",
            ),
            (
                resume_keys(&words(&["lazygit"]), Some(&directory)).unwrap(),
                "35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1",
            ),
            (
                "clear=1".into(),
                "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93",
            ),
        ] {
            assert_eq!(
                resume_sequence(74877, 1_795_543_200, &keys, TOKEN),
                format!("\x1b]7577;pid=74877:time=1795543200:{keys}:mac={mac}\x1b\\")
            );
        }
    }

    #[test]
    fn refuses_arguments_the_protocol_cannot_carry() {
        assert!(resume_keys(&["a\nb".into()], None).is_none());
        assert!(resume_keys(&["a\u{85}b".into()], None).is_none());
        assert!(resume_keys(&["a".into()], Some(&"b\x1b".into())).is_none());
        assert_eq!(
            resume_keys(&["é".into(), "".into()], None).unwrap(),
            "argv=w6k=,"
        );
    }

    #[test]
    fn withdraws_the_resume_command_without_repeating_the_token() {
        let report = Report {
            message: None,
            resume: Some(Resume {
                token: TOKEN.into(),
                keys: "argv=YQ==".into(),
            }),
        };
        assert!(report.sequence(State::Working).contains(":argv=YQ==:mac="));
        for state in [State::Done, State::Error, State::Idle] {
            let sequence = report.sequence(state);
            assert!(sequence.contains(":clear=1:mac=") && !sequence.contains("argv"));
            assert!(!sequence.contains(TOKEN));
        }
    }
}
