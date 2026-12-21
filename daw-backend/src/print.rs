//! Printing that can't crash the app. The standard macros panic if the output can't be written, as when Xcode's
//! console falls behind, and on the audio thread that ends the app. These drop the message instead.
//!
//! Every crate includes this file before its other modules, which makes these replace the standard ones in it.

#[allow(unused_macros)]
macro_rules! eprintln {
    () => {{ let _ = std::io::Write::write_all(&mut std::io::stderr(), b"\n"); }};
    ($($arg:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{}\n", format_args!($($arg)*))); }};
}

#[allow(unused_macros)]
macro_rules! eprint {
    ($($arg:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!($($arg)*)); }};
}

#[allow(unused_macros)]
macro_rules! println {
    () => {{ let _ = std::io::Write::write_all(&mut std::io::stdout(), b"\n"); }};
    ($($arg:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{}\n", format_args!($($arg)*))); }};
}

#[allow(unused_macros)]
macro_rules! print {
    ($($arg:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stdout(), format_args!($($arg)*)); }};
}
