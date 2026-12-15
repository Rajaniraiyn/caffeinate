//! Android: a `PowerManager` partial wake lock for idle and system requests,
//! and `FLAG_KEEP_SCREEN_ON` on the current activity's window for display.
//!
//! The app's manifest needs `android.permission.WAKE_LOCK`. The process's
//! `android_context` must be the current activity.

use std::{io, sync::Mutex};

use jni::{
    Env, JavaVM,
    errors::{Error, Result as JniResult},
    jni_sig, jni_str,
    objects::{Global, JObject},
    strings::JNIStr,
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
    wake_lock: Option<Global<JObject<'static>>>,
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
            // Moving the lock in deletes its reference while the thread is attached.
            let _ = with_context(move |env, _| {
                env.call_method(&lock, jni_str!("release"), jni_sig!("()V"), &[])
                    .map(drop)
            });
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
        with_context(|env, activity| set_screen_flag(env, activity, jni_str!("addFlags")))?;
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
        with_context(|env, activity| set_screen_flag(env, activity, jni_str!("clearFlags")))?;
    }
    Ok(())
}

fn acquire_wake_lock(env: &mut Env, context: &JObject) -> JniResult<Global<JObject<'static>>> {
    let name = env.new_string("power")?;
    let manager = env
        .call_method(
            context,
            jni_str!("getSystemService"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[(&name).into()],
        )?
        .l()?;
    if manager.is_null() {
        return Err(Error::NullPtr("getSystemService(\"power\")"));
    }
    let tag = env.new_string("caffeinate")?;
    let lock = env
        .call_method(
            &manager,
            jni_str!("newWakeLock"),
            jni_sig!("(ILjava/lang/String;)Landroid/os/PowerManager$WakeLock;"),
            &[PARTIAL_WAKE_LOCK.into(), (&tag).into()],
        )?
        .l()?;
    env.call_method(&lock, jni_str!("acquire"), jni_sig!("()V"), &[])?;
    env.new_global_ref(lock)
}

fn set_screen_flag(env: &mut Env, activity: &JObject, method: &JNIStr) -> JniResult<()> {
    let window = env
        .call_method(
            activity,
            jni_str!("getWindow"),
            jni_sig!("()Landroid/view/Window;"),
            &[],
        )?
        .l()?;
    if window.is_null() {
        return Err(Error::NullPtr("Activity.getWindow()"));
    }
    env.call_method(
        &window,
        method,
        jni_sig!("(I)V"),
        &[FLAG_KEEP_SCREEN_ON.into()],
    )?;
    Ok(())
}

/// Run `call` with the process's JVM and Android context. A Java exception becomes an error.
fn with_context<T>(call: impl FnOnce(&mut Env, &JObject) -> JniResult<T>) -> io::Result<T> {
    let context = ndk_context::android_context();
    // SAFETY: the VM lives as long as the process.
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) };
    let activity = context.context().cast();
    vm.attach_current_thread_for_scope(|env| {
        // SAFETY: a global reference the host keeps for the life of the process.
        // The cast borrows it, so it is not deleted here.
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity) }?;
        call(env, &activity)
    })
    .map_err(|error| match error {
        // The error's own message includes a stack trace.
        Error::CaughtJavaException { name, msg, .. } => {
            let kind = if name == "java.lang.SecurityException" {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::Other
            };
            io::Error::new(kind, format!("{name}: {msg}"))
        }
        error => io::Error::other(error),
    })
}
