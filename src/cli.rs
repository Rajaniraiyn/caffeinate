use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fmt,
    num::NonZeroU32,
    str::FromStr,
    time::{Duration, UNIX_EPOCH},
};

const VERSION: &str = concat!("caffeinate ", env!("CARGO_PKG_VERSION"), "\n");
const HELP: &str = "\
Keep your computer awake from the command line.

Usage: caffeinate [FLAGS] [COMMAND] [ARGUMENT]...

Arguments:
  [COMMAND]                Command to run while the request is active.
  [ARGUMENT]...            Arguments passed through to the command.

Flags:
  -d, --display            Keep the display on and prevent idle sleep.
  -i, --idle               Prevent idle sleep. This is the default.
  -s, --system             Request system sleep inhibition.
  -u, --user-active        Keep the display active for five seconds or for the
                           specified timeout.
  -t, --timeout <SECONDS>  Release the request after this many seconds. Zero
                           means no timeout.
  -w, --wait <PID>         Stop when this process exits. A command takes
                           precedence.
  -m, --disk               Prevent disk idle sleep where supported.
      --resumable          Let the terminal run the command again after the
                           terminal restarts.
  -h, --help               Print help
  -V, --version            Print version
";
const SLASHES: &str = if cfg!(windows) {
    "\nSlash switches are case-insensitive.\n"
} else {
    ""
};

#[derive(Debug, Default)]
pub struct Options {
    pub display: bool,
    pub idle: bool,
    pub system: bool,
    pub user_active: bool,
    pub disk: bool,
    /// Report the command, so the terminal can run it again.
    pub resumable: bool,
    pub wait: Option<NonZeroU32>,
    timeout: Option<u64>,
    /// When a request that the terminal brought back ends, as Unix time.
    until: Option<u64>,
}

/// Text to print instead of holding a request.
#[derive(Debug, PartialEq)]
pub enum Exit {
    Output(String),
    Usage(String),
}

/// A request as one word, such as `display.system.until-1795543200`. Terminals
/// that match resume commands against rules can allow it with a single pattern.
#[derive(Default)]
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
    type Err = ();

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
                    let until = word.strip_prefix("until-").ok_or(())?;
                    saved.until = Some(until.parse().map_err(drop)?);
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
        let until = self.until.map(|until| {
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
        Saved {
            idle: self.idle,
            display: self.display,
            system: self.system,
            user_active: self.user_active,
            disk: self.disk,
            until: timeout
                .map(|seconds| now.saturating_add(seconds))
                .into_iter()
                .chain(self.until)
                .min(),
        }
    }

    fn restore(&mut self, saved: Saved) {
        self.idle |= saved.idle;
        self.display |= saved.display;
        self.system |= saved.system;
        self.user_active |= saved.user_active;
        self.disk |= saved.disk;
        self.until = saved.until;
        self.resumable = true;
    }
}

/// Parse the options, and return the command that follows them unchanged.
pub fn parse(args: &[OsString]) -> Result<(Options, &[OsString]), Exit> {
    use lexopt::Arg::{Long, Short, Value};

    let mut options = Options::default();
    // Only options are read from the normalized words.
    let mut parser = lexopt::Parser::from_args(args.iter().map(|arg| slash_switch(arg)));
    loop {
        let Some(arg) = parser.next().map_err(syntax)? else {
            return Ok((options, &[]));
        };
        match arg {
            Short('d') | Long("display") => options.display = true,
            Short('i') | Long("idle") => options.idle = true,
            Short('s') | Long("system") => options.system = true,
            Short('u') | Long("user-active") => options.user_active = true,
            Short('m') | Long("disk") => options.disk = true,
            Long("resumable") => options.resumable = true,
            Short('t') | Long("timeout") => {
                options.timeout = Some(value(&mut parser, "--timeout")?);
            }
            Short('w') | Long("wait") => options.wait = Some(value(&mut parser, "--wait")?),
            // A terminal runs this to continue a request it saved.
            Long("resume") => options.restore(value(&mut parser, "--resume")?),
            Short('h') | Long("help") => {
                return Err(Exit::Output([VERSION, HELP, SLASHES].concat()));
            }
            Short('V') | Long("version") => return Err(Exit::Output(VERSION.into())),
            Value(_) => {
                let rest = parser.raw_args().map_err(syntax)?.count();
                return Ok((options, &args[args.len() - rest - 1..]));
            }
            _ => return Err(usage(arg.unexpected())),
        }
    }
}

fn value<T: FromStr>(parser: &mut lexopt::Parser, option: &str) -> Result<T, Exit> {
    let value = parser.value().map_err(syntax)?;
    let value = value.to_string_lossy();
    value
        .parse()
        .map_err(|_| usage(format_args!("invalid value '{value}' for '{option}'")))
}

fn syntax(error: lexopt::Error) -> Exit {
    match error {
        // Its own message uses debug formatting, which release builds leave out.
        lexopt::Error::UnexpectedValue { option, .. } => {
            usage(format_args!("option '{option}' does not take a value"))
        }
        error => usage(error),
    }
}

fn usage(problem: impl fmt::Display) -> Exit {
    Exit::Usage(format!(
        "caffeinate: {problem}\nFor more information, try '--help'.\n"
    ))
}

#[cfg(not(windows))]
fn slash_switch(arg: &OsStr) -> Cow<'_, OsStr> {
    Cow::Borrowed(arg)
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
        let (options, command) = parse(&args).unwrap();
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
        assert!(parse(&[]).is_ok());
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
        let (options, command) = parse(&args).unwrap();
        assert!(options.display);
        assert_eq!(command, &args[2..]);

        let args = ["tool.exe", "--", "/?", "/d"].map(OsString::from);
        assert_eq!(parse(&args).unwrap().1, &args);
    }

    #[cfg(unix)]
    #[test]
    fn accepts_absolute_command_paths() {
        let args = ["/bin/sh", "-c", "exit 7"].map(OsString::from);
        assert_eq!(parse(&args).unwrap().1, &args);
    }

    #[cfg(windows)]
    #[test]
    fn accepts_slash_switches() {
        let args = ["/DISPLAY", "/T", "2", "/WAIT", "32"].map(OsString::from);
        let (options, _) = parse(&args).unwrap();
        assert!(options.display);
        assert_eq!(options.timeout(), Some(Duration::from_secs(2)));
        assert_eq!(options.wait.map(NonZeroU32::get), Some(32));
    }

    #[test]
    fn continues_a_saved_request() {
        let options = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            parse(&args).unwrap().0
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
            assert!(matches!(parse(&args), Err(Exit::Usage(_))), "{invalid}");
        }
    }

    #[test]
    fn prints_help_and_the_version() {
        let output = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            match parse(&args) {
                Err(Exit::Output(text)) => text,
                other => panic!("{args:?} gave {other:?}"),
            }
        };
        #[cfg(windows)]
        assert!(output(&["/?"]) == output(&["/HELP"]) && output(&["/h"]).contains("Slash"));
        assert_eq!(output(&["-V"]), output(&["--version"]));
        assert_eq!(output(&["-t", "1", "--help"]), output(&["-dh"]));
        let help = output(&["-h"]);
        assert!(help.starts_with(&output(&["-V"])));
        assert!(
            help.lines()
                .all(|line| line.len() <= 80 && line.trim_end() == line)
        );
    }

    #[test]
    fn accepts_every_way_to_give_a_value() {
        for args in [
            &["-t2"][..],
            &["-t=2"],
            &["-dt", "2"],
            &["--timeout=2"],
            &["-t9", "-t", "+02"],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let (options, command) = parse(&args).unwrap();
            assert_eq!(options.timeout(), Some(Duration::from_secs(2)), "{args:?}");
            assert!(command.is_empty());
        }
    }

    #[test]
    fn rejects_what_it_does_not_understand() {
        for args in [
            &["--wait", "0"][..],
            &["--wait", "4294967296"],
            &["-w", "-1"],
            &["-w"],
            &["--timeout", "bad"],
            &["--timeout=", "1"],
            &["-t", "-1"],
            &["-t", "7seconds"],
            &["-t", "0x10"],
            &["-ti", "1"],
            &["--time", "1"],
            &["-x"],
            &["--idle=1"],
            &["-i", "--bogus", "make"],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(matches!(parse(&args), Err(Exit::Usage(_))), "{args:?}");
        }
    }
}
