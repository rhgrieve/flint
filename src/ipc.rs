use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("flint.sock")
}

/// Send a command to the running daemon. Starts the daemon if none is running.
pub fn send(args: &[String]) -> anyhow::Result<()> {
    let line = serde_json::to_string(args)? + "\n";
    if let Ok(mut s) = UnixStream::connect(socket_path()) {
        s.write_all(line.as_bytes())?;
        return Ok(());
    }
    // No daemon: start one detached, then retry. A fresh daemon is hidden, so
    // "toggle" becomes "show".
    let exe = std::env::current_exe()?;
    std::process::Command::new("setsid")
        .arg("-f")
        .arg(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    let mut args = args.to_vec();
    if args.first().map(|a| a == "toggle").unwrap_or(false) {
        args[0] = "show".into();
    }
    let line = serde_json::to_string(&args)? + "\n";
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(mut s) = UnixStream::connect(socket_path()) {
            s.write_all(line.as_bytes())?;
            return Ok(());
        }
    }
    anyhow::bail!("flint daemon did not start")
}

/// Bind the socket and forward each received command to `tx`.
/// Returns Err if another daemon is already listening.
pub fn listen(tx: async_channel::Sender<Vec<String>>) -> anyhow::Result<()> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        anyhow::bail!("another flint daemon is already running");
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_ok() {
                if let Ok(args) = serde_json::from_str::<Vec<String>>(line.trim()) {
                    let _ = tx.send_blocking(args);
                }
            }
        }
    });
    Ok(())
}
