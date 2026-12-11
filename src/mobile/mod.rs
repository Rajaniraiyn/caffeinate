#[cfg_attr(target_os = "android", path = "android.rs")]
#[cfg_attr(target_os = "ios", path = "ios.rs")]
mod power;

use crate::{Request, Target};
pub(crate) use power::Power;
use std::{io, thread, time::Duration};

/// Mobile platforms cannot watch another process.
pub(crate) enum Process {}

impl Process {
    pub(crate) fn open(_: u32) -> io::Result<Option<Self>> {
        Err(unsupported("Process waits are unavailable."))
    }
}

pub(crate) fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

pub(crate) fn update(_: &mut Power, _: &Request, _: bool) -> io::Result<()> {
    Ok(())
}

pub(crate) fn wait(
    _: &Power,
    target: &mut Target<'_>,
    duration: Option<Duration>,
) -> io::Result<bool> {
    match target {
        Target::Idle => {
            thread::sleep(
                duration
                    .unwrap_or(Duration::MAX)
                    .min(Duration::from_secs(86_400)),
            );
            Ok(false)
        }
        Target::Process(process) => match **process {},
    }
}
