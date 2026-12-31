//! `println!`, `print!` and `eprintln!` for all of Rally, without the standard ones' panic when nobody is reading any
//! more, as in `rally status | head` (RAL-279, RAL-379): what's left is dropped, and the command ends as it would
//! have. Any other failure, such as a full disk, is said, and the command fails.
//!
//! These take the standard names, so that code using them can't get the others by mistake. lib.rs has them for the
//! library, and main.rs its own three lines for the command, which is another crate.

use std::fmt::Arguments;
use std::io::{ErrorKind, Write as _};

macro_rules! print {
    ($($arg:tt)*) => { $crate::print::out(format_args!($($arg)*)) };
}

macro_rules! println {
    ($($arg:tt)*) => { $crate::print::line(format_args!($($arg)*)) };
}

macro_rules! eprintln {
    ($($arg:tt)*) => { $crate::print::error_line(format_args!($($arg)*)) };
}

/// Writes `text` at once.
pub fn out(text: Arguments) {
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout.write_fmt(text).and_then(|()| stdout.flush())
        && error.kind() != ErrorKind::BrokenPipe
    {
        error_line(format_args!("rally: can't write the output: {error}"));
        std::process::exit(1);
    }
}

pub fn line(text: Arguments) {
    out(format_args!("{text}\n"));
}

/// Nobody could be told that this failed.
pub fn error_line(text: Arguments) {
    let _ = writeln!(std::io::stderr(), "{text}");
}
