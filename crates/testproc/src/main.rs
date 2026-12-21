//! Tiny cross-platform helper process used by runner/cancellation tests.
//!
//! Usage: `jbb-testproc <mode> [args]`
//!   sleep <secs>            sleep, printing a heartbeat
//!   spawn-child <secs>      spawn a `sleep` grandchild, print its pid, then sleep
//!   emit <lines> <bytes>    print N lines of the given width
//!   long-line <bytes>       print one very long line
//!   exit <code>             print a line and exit with the code
//!   env                     print the names of all environment variables
//!   print <text>            print text verbatim
//!   spawn-detached <secs>   spawn a silent `sleep` grandchild, print its pid, and exit 0 at once
//!   getenv <NAME>           print `NAME=<value>` (or `NAME=<unset>`)
//!   progress                print three progress updates separated by bare carriage returns
//!   cwd                     print the working directory

use std::io::Write;
use std::process::Command;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("");
    let num = |i: usize| -> u64 { args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0) };
    let stdout = std::io::stdout();
    match mode {
        "sleep" => {
            println!("sleeping pid={}", std::process::id());
            let _ = stdout.lock().flush();
            std::thread::sleep(Duration::from_secs(num(1)));
        }
        "spawn-child" => {
            let exe = std::env::current_exe().expect("exe path");
            let mut child = Command::new(exe)
                .args(["sleep", &num(1).to_string()])
                .spawn()
                .expect("spawn grandchild");
            println!("child_pid={}", child.id());
            println!("parent_pid={}", std::process::id());
            let _ = stdout.lock().flush();
            // Stay alive as long as the grandchild does.
            let _ = child.wait();
        }
        "spawn-detached" => {
            let exe = std::env::current_exe().expect("exe path");
            #[allow(clippy::zombie_processes)] // left behind on purpose
            let child = Command::new(exe)
                .args(["sleep", &num(1).to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn grandchild");
            println!("child_pid={}", child.id());
            let _ = stdout.lock().flush();
            // Exit without waiting: the grandchild is left behind like a build daemon.
        }
        "getenv" => {
            let name = args.get(1).cloned().unwrap_or_default();
            let value = std::env::var(&name).unwrap_or_else(|_| "<unset>".to_string());
            println!("{name}={value}");
        }
        "progress" => {
            let mut out = stdout.lock();
            let _ = write!(out, "progress 1%\rprogress 50%\rprogress 100%\r\ndone\n");
        }
        "emit" => {
            let width = num(2) as usize;
            let mut out = stdout.lock();
            for i in 0..num(1) {
                let mut line = format!("line {i} ");
                while line.len() < width {
                    line.push('x');
                }
                let _ = writeln!(out, "{line}");
            }
        }
        "long-line" => {
            let line = "y".repeat(num(1) as usize);
            println!("{line}");
            println!("after-long-line");
        }
        "exit" => {
            println!("exiting with {}", num(1));
            eprintln!("stderr line");
            std::process::exit(num(1) as i32);
        }
        "env" => {
            let mut names: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
            names.sort();
            for n in names {
                println!("ENV {n}");
            }
        }
        "print" => println!("{}", args.get(1).cloned().unwrap_or_default()),
        "cwd" => println!(
            "{}",
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ),
        _ => {
            eprintln!("unknown mode");
            std::process::exit(64);
        }
    }
}
