//! iOS: `UIApplication.idleTimerDisabled`, set on the main thread.
//!
//! This only keeps the screen awake while the app is in the foreground.
//! Background execution is out of scope.

use std::{io, sync::Mutex};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_ui_kit::UIApplication;

use super::unsupported;
use crate::Request;

/// Guards holding the idle timer off. The last one to drop restores it.
static HOLDS: Mutex<usize> = Mutex::new(0);

pub(crate) struct Power;

impl Power {
    pub(crate) fn start(request: &Request) -> io::Result<Self> {
        if request.system || request.user_active {
            return Err(unsupported("Only idle and display requests are available."));
        }
        let mut holds = HOLDS.lock().unwrap_or_else(|error| error.into_inner());
        if *holds == 0 {
            set_idle_timer_disabled(true);
        }
        *holds += 1;
        Ok(Self)
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        let mut holds = HOLDS.lock().unwrap_or_else(|error| error.into_inner());
        *holds = holds.saturating_sub(1);
        if *holds == 0 {
            set_idle_timer_disabled(false);
        }
    }
}

/// Apply the setting on the main thread, without blocking the caller off it.
fn set_idle_timer_disabled(disabled: bool) {
    let apply = move |mtm| UIApplication::sharedApplication(mtm).setIdleTimerDisabled(disabled);
    match MainThreadMarker::new() {
        Some(mtm) => apply(mtm),
        None => DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                apply(mtm);
            }
        }),
    }
}
