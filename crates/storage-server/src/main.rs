//! iso4-storage-server: holds the files of databases (DESIGN.md §18).
//!
//! `iso4-storage-server --data <dir> --control <path>`

use std::path::PathBuf;

use iso4_storage_server::{log, Limits, Server};

fn fatal(why: std::fmt::Arguments<'_>) -> ! {
    log(why);
    std::process::exit(1);
}

fn main() {
    let (mut data, mut control) = (None, None);
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().map(PathBuf::from);
        match (arg.to_str(), value) {
            (Some("--data"), Some(path)) => data = Some(path),
            (Some("--control"), Some(path)) => control = Some(path),
            _ => fatal(format_args!("unknown argument or no value: {arg:?}")),
        }
    }
    let (Some(data), Some(control)) = (data, control) else {
        fatal(format_args!(
            "--data <dir> and --control <path> are required"
        ));
    };
    allow_many_files();
    match Server::open(&data, &control, Limits::default()) {
        Ok(server) => {
            log(format_args!("listening on {}", control.display()));
            server.run()
        }
        Err(e) => fatal(format_args!("{}: {e}", data.display())),
    }
}

/// An open database takes three files here, and the usual soft limit is 1024.
fn allow_many_files() {
    // SAFETY: zeroed rlimit, filled by the kernel.
    let mut files: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers to a local rlimit.
    let raised = unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) == 0 && {
            files.rlim_cur = files.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &files) == 0
        }
    };
    if !raised {
        log(format_args!(
            "limit of open files stays: {}",
            std::io::Error::last_os_error()
        ));
    }
}
