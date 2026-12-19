//! `farm-fake-device`: a stand-in device for tests.
//!
//! Pretends to boot for `--boot-delay`, then accepts TCP connections on
//! `--host`/`--port` (answering each with one line) until `--lifetime`
//! runs out. The `jobs/testing/fake-device.nomad.hcl` template runs it, so
//! the broker's whole lease cycle can be tested against a real Nomad
//! without emulators.
//!
//! ```text
//! farm-fake-device --host 127.0.0.1 --port 25000 --boot-delay 2s --lifetime 10m
//! ```
//!
//! `farm-fake-device --probe` is the readiness command for templates that
//! check through `nomad alloc exec`, like the Android one does with
//! `getprop sys.boot_completed`: run inside the task, it prints `1` when the
//! port in `NOMAD_IP_main`/`NOMAD_PORT_main` accepts connections and `0`
//! otherwise.

use std::io::Write as _;
use std::net::{TcpListener, TcpStream, ToSocketAddrs as _};
use std::time::{Duration, Instant};

fn parse_seconds(raw: &str) -> Result<Duration, String> {
    let (number, unit) = raw.split_at(raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len()));
    let value: u64 = number
        .parse()
        .map_err(|error| format!("bad duration {raw:?}: {error}"))?;
    let seconds = match unit {
        "" | "s" => value,
        "m" => value * 60,
        "h" => value * 3600,
        other => return Err(format!("bad duration unit {other:?} in {raw:?}")),
    };
    Ok(Duration::from_secs(seconds))
}

#[derive(Debug)]
struct Options {
    host: String,
    port: u16,
    boot_delay: Duration,
    lifetime: Duration,
}

fn options(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        host: "127.0.0.1".to_owned(),
        port: 0,
        boot_delay: Duration::ZERO,
        lifetime: Duration::from_secs(600),
    };
    let mut args = args.skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--host" => options.host = value,
            "--port" => {
                options.port = value
                    .parse()
                    .map_err(|error| format!("bad port {value:?}: {error}"))?;
            }
            "--boot-delay" => options.boot_delay = parse_seconds(&value)?,
            "--lifetime" => options.lifetime = parse_seconds(&value)?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if options.port == 0 {
        return Err("--port is required".to_owned());
    }
    Ok(options)
}

/// Prints `1` if the task's `main` port accepts a connection, `0` if not.
fn probe() -> Result<(), String> {
    let var = |key: &str| std::env::var(key).map_err(|_missing| format!("{key} is not set"));
    let host = var("NOMAD_IP_main")?;
    let port: u16 = var("NOMAD_PORT_main")?
        .parse()
        .map_err(|error| format!("bad NOMAD_PORT_main: {error}"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let answers = (host, port)
        .to_socket_addrs()
        .map_err(|error| error.to_string())?
        .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok());
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{}", u8::from(answers)).map_err(|error| error.to_string())
}

fn main() -> Result<(), String> {
    if std::env::args().nth(1).as_deref() == Some("--probe") {
        return probe();
    }
    let options = options(std::env::args())?;
    let started = Instant::now();
    std::thread::sleep(options.boot_delay);

    let host = options.host.trim_start_matches('[').trim_end_matches(']');
    let listener = TcpListener::bind((host, options.port))
        .map_err(|error| format!("cannot listen on {host}:{}: {error}", options.port))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;

    while started.elapsed() < options.lifetime {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // A client that hangs up first is fine.
                stream.write_all(b"fake-device ready\n").unwrap_or_default();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("accept failed: {error}")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        std::iter::once("farm-fake-device".to_owned()).chain(list.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn reads_flags() {
        let options = options(args(&[
            "--host",
            "::1",
            "--port",
            "25000",
            "--boot-delay",
            "2s",
            "--lifetime",
            "10m",
        ]))
        .unwrap();
        assert_eq!(options.host, "::1");
        assert_eq!(options.port, 25000);
        assert_eq!(options.boot_delay, Duration::from_secs(2));
        assert_eq!(options.lifetime, Duration::from_secs(600));
    }

    #[test]
    fn rejects_bad_flags() {
        options(args(&[])).unwrap_err();
        options(args(&["--port"])).unwrap_err();
        options(args(&["--port", "1", "--lifetime", "3d"])).unwrap_err();
        options(args(&["--color", "red"])).unwrap_err();
    }
}
