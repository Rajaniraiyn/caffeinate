//! Android: a `PowerManager` partial wake lock for idle and system requests,
//! and `FLAG_KEEP_SCREEN_ON` on the current activity's window for display.
//!
//! The app's manifest needs `android.permission.WAKE_LOCK`. The process's
//! `android_context` must be the current activity.

use std::{io, sync::Mutex};

use jni::{
    JNIEnv, JavaVM,
    errors::Result as JniResult,
    objects::{GlobalRef, JObject},
};

use super::unsupported;
use crate::Request;

/// `PowerManager.PARTIAL_WAKE_LOCK`.
const PARTIAL_WAKE_LOCK: i32 = 1;
/// `WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON`.
const FLAG_KEEP_SCREEN_ON: i32 = 0x80;

/// Guards holding the screen flag. The last one to drop clears it.
static SCREEN_HOLDS: Mutex<usize> = Mutex::new(0);

pub(crate) struct Power {
    wake_lock: Option<GlobalRef>,
    screen: bool,
}

impl Power {
    pub(crate) fn start(request: &Request) -> io::Result<Self> {
        if request.user_active {
            return Err(unsupported("User activity requests are unavailable."));
        }
        // Dropping a partly built value releases whatever it already holds.
        let mut power = Self {
            wake_lock: None,
            screen: false,
        };
        if request.keep_idle() || request.system {
            power.wake_lock = Some(with_context(acquire_wake_lock)?);
        }
        if request.display {
            hold_screen()?;
            power.screen = true;
        }
        Ok(power)
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        if let Some(lock) = self.wake_lock.take() {
            let _ = with_context(|env, _| env.call_method(&lock, "release", "()V", &[]).map(drop));
        }
        if self.screen {
            let _ = release_screen();
        }
    }
}

fn hold_screen() -> io::Result<()> {
    let mut holds = SCREEN_HOLDS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if *holds == 0 {
        with_context(|env, activity| set_screen_flag(env, activity, "addFlags"))?;
    }
    *holds += 1;
    Ok(())
}

fn release_screen() -> io::Result<()> {
    let mut holds = SCREEN_HOLDS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *holds = holds.saturating_sub(1);
    if *holds == 0 {
        with_context(|env, activity| set_screen_flag(env, activity, "clearFlags"))?;
    }
    Ok(())
}

fn acquire_wake_lock(env: &mut JNIEnv, context: &JObject) -> JniResult<GlobalRef> {
    let name = env.new_string("power")?;
    let manager = env
        .call_method(
            context,
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;",
            &[(&name).into()],
        )?
        .l()?;
    if manager.is_null() {
        return Err(jni::errors::Error::NullPtr("getSystemService(\"power\")"));
    }
    let tag = env.new_string("caffeinate")?;
    let lock = env
        .call_method(
            &manager,
            "newWakeLock",
            "(ILjava/lang/String;)Landroid/os/PowerManager$WakeLock;",
            &[PARTIAL_WAKE_LOCK.into(), (&tag).into()],
        )?
        .l()?;
    env.call_method(&lock, "acquire", "()V", &[])?;
    env.new_global_ref(lock)
}

fn set_screen_flag(env: &mut JNIEnv, activity: &JObject, method: &str) -> JniResult<()> {
    let window = env
        .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?
        .l()?;
    if window.is_null() {
        return Err(jni::errors::Error::NullPtr("Activity.getWindow()"));
    }
    env.call_method(&window, method, "(I)V", &[FLAG_KEEP_SCREEN_ON.into()])?;
    Ok(())
}

/// Run `call` with the process's JVM and Android context, clearing any pending Java exception.
fn with_context<T>(call: impl FnOnce(&mut JNIEnv, &JObject) -> JniResult<T>) -> io::Result<T> {
    let context = ndk_context::android_context();
    // SAFETY: the VM lives as long as the process.
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) }.map_err(io::Error::other)?;
    let mut env = vm.attach_current_thread().map_err(io::Error::other)?;
    // SAFETY: a global reference the host keeps for the life of the process.
    let context = unsafe { JObject::from_raw(context.context().cast()) };
    call(&mut env, &context).map_err(|error| {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        io::Error::other(error)
    })
}
