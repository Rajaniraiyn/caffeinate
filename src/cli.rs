#[cfg(windows)]
use std::borrow::Cow;
#[cfg(windows)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};
use usage_rs::embedded::{Exit, Outcome};
use usage_rs::{Cli, Error, Event, Parser};

/// Keep your computer awake from the command line.
#[derive(Cli, Debug)]
#[usage(
    bin = "caffeinate",
    version,
    unknown_flags = "error",
    disable_help_subcommand
)]
#[cfg_attr(windows, usage(after_help = "Slash switches are case-insensitive."))]
pub struct Options {
    /// Keep the display on and prevent idle sleep.
    #[usage(short, long)]
    pub display: bool,

    /// Prevent idle sleep. This is the default.
    #[usage(short, long)]
    pub idle: bool,

    /// Request system sleep inhibition.
    #[usage(short, long)]
    pub system: bool,

    /// Keep the display active for five seconds or for the specified timeout.
    #[usage(short, long)]
    pub user_active: bool,

    /// Release the request after this many seconds. Zero means no timeout.
    #[usage(short = 't', long, value_name = "SECONDS")]
    timeout: Option<u64>,

    /// Stop when this process exits. A command takes precedence.
    #[usage(short, long, value_name = "PID")]
    pub wait: Option<NonZeroU32>,

    /// Prevent disk idle sleep where supported.
    #[usage(short = 'm', long)]
    pub disk: bool,

    /// Let the terminal run the command again after the terminal restarts.
    #[usage(long)]
    pub resumable: bool,

    /// Continue a request that a terminal saved.
    #[usage(long, value_name = "REQUEST", hide)]
    resume: Option<Saved>,

    /// Command to run while the request is active.
    #[usage(double_dash = "automatic", value_name = "COMMAND")]
    _command: Option<OsString>,

    /// Arguments passed through to the command.
    #[usage(double_dash = "preserve", value_name = "ARGUMENT")]
    _arguments: Vec<OsString>,
}

/// A request as one word, such as `display.system.until-1795543200`. Terminals
/// that match resume commands against rules can allow it with a single pattern.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Saved {
    idle: bool,
    display: bool,
    system: bool,
    user_active: bool,
    disk: bool,
    /// The Unix time when the request ends. A timeout would start over.
    until: Option<u64>,
}

impl fmt::Display for Saved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Idle is the default, so it stands in for an empty request.
        let others = self.display || self.system || self.user_active || self.disk;
        let mut separator = "";
        for (set, name) in [
            (self.idle || !others, "idle"),
            (self.display, "display"),
            (self.system, "system"),
            (self.user_active, "user-active"),
            (self.disk, "disk"),
        ] {
            if set {
                write!(formatter, "{separator}{name}")?;
                separator = ".";
            }
        }
        match self.until {
            Some(until) => write!(formatter, "{separator}until-{until}"),
            None => Ok(()),
        }
    }
}

impl FromStr for Saved {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut saved = Self::default();
        for word in text.split('.') {
            match word {
                "idle" => saved.idle = true,
                "display" => saved.display = true,
                "system" => saved.system = true,
                "user-active" => saved.user_active = true,
                "disk" => saved.disk = true,
                _ => {
                    let until = word
                        .strip_prefix("until-")
                        .and_then(|time| time.parse().ok());
                    saved.until = Some(until.ok_or_else(|| format!("unknown request {word:?}"))?);
                }
            }
        }
        Ok(saved)
    }
}

impl Options {
    pub fn timeout(&self) -> Option<Duration> {
        let timeout = self
            .timeout
            .filter(|&seconds| seconds != 0)
            .map(Duration::from_secs);
        let until = self.resume.and_then(|saved| saved.until).map(|until| {
            // Zero means no timeout, so an expired request keeps a moment.
            Duration::from_secs(until)
                .saturating_sub(UNIX_EPOCH.elapsed().unwrap_or_default())
                .max(Duration::from_millis(1))
        });
        timeout.into_iter().chain(until).min()
    }

    /// The request to continue after the terminal restarts.
    pub fn save(&self) -> Saved {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
        let timeout = self.timeout.filter(|&seconds| seconds != 0);
        let until = self.resume.and_then(|saved| saved.until);
        Saved {
            idle: self.idle,
            display: self.display,
            system: self.system,
            user_active: self.user_active,
            disk: self.disk,
            until: timeout
                .map(|seconds| now.saturating_add(seconds))
                .into_iter()
                .chain(until)
                .min(),
        }
    }

    fn restore(mut self) -> Self {
        if let Some(saved) = self.resume {
            self.idle |= saved.idle;
            self.display |= saved.display;
            self.system |= saved.system;
            self.user_active |= saved.user_active;
            self.disk |= saved.disk;
            self.resumable = true;
        }
        self
    }
}

pub fn parse(args: &[OsString]) -> Outcome<(Options, &[OsString])> {
    #[cfg(windows)]
    let normalized: Vec<_> = args.iter().map(|arg| slash_switch(arg)).collect();
    #[cfg(windows)]
    let words: Vec<_> = normalized.iter().map(Cow::as_ref).collect();
    #[cfg(not(windows))]
    let words: Vec<_> = args.iter().map(OsString::as_os_str).collect();
    let mut parser = Parser::new(Options::command(), &words);
    let mut count = 0;
    while let Some(Ok(event)) = parser.next_event() {
        count += usize::from(matches!(event, Event::Arg { .. }));
    }
    // Parse only the options. The declared trailing arguments locate the original
    // command without converting or copying its arguments.
    let command_start = args.len() - count;
    let options = &words[..command_start];
    match Options::parse_from(options) {
        Ok(options) => Outcome::Parsed((options.restore(), &args[command_start..])),
        Err(Error::Help { cmd, long }) => Outcome::Exit(Exit {
            text: Options::render_help(cmd, long).unwrap_or_default(),
            stderr: false,
            code: 0,
        }),
        Err(Error::Version { .. }) => Outcome::Exit(Exit {
            text: concat!("caffeinate ", env!("CARGO_PKG_VERSION"), "\n").into(),
            stderr: false,
            code: 0,
        }),
        Err(error) => Outcome::Exit(Exit {
            text: Options::render_failure(options, &error),
            stderr: true,
            code: 2,
        }),
    }
}

#[cfg(windows)]
fn slash_switch(arg: &OsStr) -> Cow<'_, OsStr> {
    if !arg.as_encoded_bytes().starts_with(b"/") {
        return Cow::Borrowed(arg);
    }
    match arg.to_str().and_then(|text| text.strip_prefix('/')) {
        Some("?" | "h" | "H") => Cow::Borrowed(OsStr::new("--help")),
        Some(name) if !name.is_empty() => {
            let mut switch = String::with_capacity(name.len() + 2);
            switch.push_str(if name.len() == 1 { "-" } else { "--" });
            switch.push_str(name);
            switch.make_ascii_lowercase();
            Cow::Owned(switch.into())
        }
        _ => Cow::Borrowed(arg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_short_bundles_and_long_flags() {
        let args = ["-disum", "--wait", "32", "-t2", "--timeout=16"].map(OsString::from);
        let (options, command) = parse(&args).parsed().unwrap();
        assert!(
            options.display
                && options.idle
                && options.system
                && options.user_active
                && options.disk
        );
        assert_eq!(options.timeout(), Some(Duration::from_secs(16)));
        assert_eq!(options.wait.map(NonZeroU32::get), Some(32));
        assert!(command.is_empty());
        assert!(parse(&[]).parsed().is_some());
    }

    #[test]
    fn keeps_the_original_command_arguments() {
        let mut args = ["-d", "--", "/tool", "/TIMEOUT", "--", "", "café", "-h"]
            .map(OsString::from)
            .to_vec();
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            args.push(OsString::from_wide(&[0xd800]));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            args.push(OsString::from_vec(vec![0xff]));
        }
        let (options, command) = parse(&args).parsed().unwrap();
        assert!(options.display);
        assert_eq!(command, &args[2..]);

        let args = ["tool.exe", "--", "/?", "/d"].map(OsString::from);
        assert_eq!(parse(&args).parsed().unwrap().1, &args);
    }

    #[cfg(unix)]
    #[test]
    fn accepts_absolute_command_paths() {
        let args = ["/bin/sh", "-c", "exit 7"].map(OsString::from);
        assert_eq!(parse(&args).parsed().unwrap().1, &args);
    }

    #[cfg(windows)]
    #[test]
    fn accepts_slash_switches() {
        let args = ["/DISPLAY", "/T", "2", "/WAIT", "32"].map(OsString::from);
        let (options, _) = parse(&args).parsed().unwrap();
        assert!(options.display);
        assert_eq!(options.timeout(), Some(Duration::from_secs(2)));
        assert_eq!(options.wait.map(NonZeroU32::get), Some(32));
    }

    #[test]
    fn continues_a_saved_request() {
        let options = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            parse(&args).parsed().unwrap().0
        };
        for (args, saved) in [
            (&[][..], "idle"),
            (&["-i"], "idle"),
            (&["-du"], "display.user-active"),
            (&["-dismu", "-t0"], "idle.display.system.user-active.disk"),
            (
                &["-t", "18446744073709551615"],
                "idle.until-18446744073709551615",
            ),
        ] {
            assert_eq!(options(args).save().to_string(), saved);
            assert_eq!(options(&["--resume", saved]).save().to_string(), saved);
        }

        // The end stays fixed, and a request that has ended is not unlimited.
        let ended = options(&["--resume", "display.until-1"]);
        assert!(ended.display && !ended.idle && ended.resumable);
        assert_eq!(ended.timeout(), Some(Duration::from_millis(1)));
        assert_eq!(ended.save().to_string(), "display.until-1");
        let sooner = options(&["--resume", "idle.until-99999999999", "-t", "60"]);
        assert_eq!(sooner.timeout(), Some(Duration::from_secs(60)));
        assert!(sooner.save().until.unwrap() < 99_999_999_999);

        for invalid in ["", "display.", "until-", "until-x", "other"] {
            let args = ["--resume".into(), invalid.into()];
            assert_eq!(parse(&args).exit().unwrap().code, 2, "{invalid}");
        }
    }

    #[test]
    fn prints_the_version() {
        let args = ["--version".into()];
        let outcome = parse(&args);
        let exit = outcome.exit().unwrap();
        assert_eq!((exit.code, exit.stderr), (0, false));
        assert!(exit.text.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn uses_generated_help_and_diagnostics() {
        let help = ["--help", "-h"];
        #[cfg(windows)]
        let help = ["/?", "/HELP", help[0], help[1]];
        for help in help {
            let args = [help.into()];
            let outcome = parse(&args);
            let exit = outcome.exit().unwrap();
            assert_eq!(exit.code, 0, "{help}");
            assert!(!exit.stderr && exit.text.contains("--timeout"));
        }
        for (switch, value) in [
            ("--wait", "0"),
            ("--wait", "4294967296"),
            ("-w", "-1"),
            ("--timeout", "bad"),
            ("-t", "-1"),
            ("-t", "7seconds"),
            ("-t", "0x10"),
        ] {
            let args = [switch.into(), value.into()];
            let outcome = parse(&args);
            let exit = outcome.exit().unwrap();
            assert_eq!(exit.code, 2, "{switch} {value}");
            assert!(exit.stderr);
        }
    }
}
