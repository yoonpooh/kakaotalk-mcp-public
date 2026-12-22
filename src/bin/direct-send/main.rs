// Accessibility approach informed by channprj/kmsg (MIT); no kmsg source copied.
// Rust port of kakaotalk-mcp src/direct-send.swift (3c1d5eb) with the same command line, stdin and stdout.
mod app;
mod ffi;
mod logic;
mod selftest;

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--check-accessibility"))
    {
        if !ffi::process_trusted() {
            eprintln!("accessibility_permission_required");
            std::process::exit(1);
        }
        println!("accessibility_granted");
        return;
    }
    app::init_clock();
    ffi::autorelease_pool();
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--main-window-preflight") {
        app::main_window_preflight();
    }
    if args.iter().any(|a| a == "--self-test") {
        match selftest::run() {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                std::process::exit(0);
            }
            Err(label) => {
                println!("FAIL: {label}");
                std::process::exit(1);
            }
        }
    }
    app::run_send();
}

#[cfg(test)]
mod tests {
    #[test]
    fn self_test_passes() {
        crate::app::init_clock();
        if let Err(label) = crate::selftest::run() {
            panic!("FAIL: {label}");
        }
    }
}
