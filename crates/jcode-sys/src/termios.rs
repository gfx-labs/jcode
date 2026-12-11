//! Safe Unix terminal settings for exec handoffs.

pub fn zeroed() -> libc::termios {
    // SAFETY: termios contains only integer fields and arrays of integers.
    unsafe { std::mem::zeroed() }
}

pub fn stdin_settings() -> Option<libc::termios> {
    let mut settings = zeroed();
    // SAFETY: settings is writable for the duration of the call.
    (unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut settings) } == 0).then_some(settings)
}

pub fn restore_stdin(settings: &libc::termios) {
    // SAFETY: tcsetattr only reads the borrowed settings during this call.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, settings) };
}

pub fn make_raw(settings: &mut libc::termios) {
    // SAFETY: cfmakeraw receives exclusive access to initialized settings.
    unsafe { libc::cfmakeraw(settings) };
}

pub fn from_bytes(bytes: &[u8]) -> Option<libc::termios> {
    if bytes.len() != size_of::<libc::termios>() {
        return None;
    }
    // SAFETY: length checked above, alignment not required, and all bit
    // patterns are valid for the integer fields of termios.
    Some(unsafe { bytes.as_ptr().cast::<libc::termios>().read_unaligned() })
}
