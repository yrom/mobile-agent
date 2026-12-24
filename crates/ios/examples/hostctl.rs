//! A physical iPhone driven from this Mac without the XCTest runner: launch and
//! end apps through DVT's process control, touches through `dtuhidd`, and
//! screenshots, over the driver's CoreDevice tunnel. Nothing here needs
//! "Enable UI Automation"; there is no element tree.
//!
//! `hostctl serve <udid>` keeps one tunnel open and reads one command a line
//! on stdin, answering each with one JSON line on stdout:
//!
//! - `screen`: the screen in points and its scale
//! - `launch <bundle_id> [relaunch]`: the pid; `relaunch` ends a running one first
//! - `terminate <bundle_id>`, `running <bundle_id>`
//! - `swipe <x0> <y0> <x1> <y1> <ms>` and `tap <x> <y>`, in points, through dtuhidd only
//! - `button <home|lock>`
//! - `screenshot <path.png>`
//! - `quit`

use std::io::{self, BufRead, Write};
use std::time::Duration;

use ios::{
    Button, Devices, Dispatch, Frames, ImageFormat, Input, IosDriver, LaunchOptions, Lifecycle,
    Point, ScreenshotOptions, Swipe,
};

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32))
            }
            other => out.push(other),
        }
    }
    out
}

fn failure(error: &ios::Error) -> String {
    format!(
        "{{\"ok\":false,\"code\":\"{}\",\"error\":\"{}\"}}",
        error.code(),
        escape(&error.to_string())
    )
}

fn usage(reason: &str) -> String {
    format!(
        "{{\"ok\":false,\"code\":\"invalid_argument\",\"error\":\"{}\"}}",
        escape(reason)
    )
}

fn dispatched(dispatch: &Dispatch) -> String {
    format!(
        "{{\"ok\":true,\"path\":\"{:?}\",\"reports\":{},\"first_ms\":{:.1},\"acknowledged_ms\":{:.1}}}",
        dispatch.path,
        dispatch.reports,
        dispatch.first.as_secs_f64() * 1e3,
        dispatch.acknowledged.as_secs_f64() * 1e3
    )
}

fn numbers(words: &[&str], count: usize) -> Result<Vec<f64>, String> {
    if words.len() != count {
        return Err(format!("{count} numbers expected, got {}", words.len()));
    }
    words
        .iter()
        .map(|word| {
            word.parse::<f64>()
                .map_err(|_| format!("{word:?} is not a number"))
        })
        .collect()
}

fn handle(driver: &IosDriver, udid: &str, line: &str) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let Some((command, rest)) = words.split_first() else {
        return usage("empty command");
    };
    match (*command, rest) {
        ("screen", []) => match driver.screen(udid) {
            Ok(screen) => {
                let (width, height) = screen.points();
                format!(
                    "{{\"ok\":true,\"width\":{width},\"height\":{height},\"scale\":{}}}",
                    screen.scale
                )
            }
            Err(error) => failure(&error),
        },
        ("launch", [bundle, flags @ ..]) => {
            let options = LaunchOptions {
                terminate_running: flags.contains(&"relaunch"),
                ..LaunchOptions::new()
            };
            match driver.launch(udid, bundle, &options) {
                Ok(launched) => format!(
                    "{{\"ok\":true,\"pid\":{},\"elapsed_ms\":{:.1}}}",
                    launched.pid,
                    launched.elapsed.as_secs_f64() * 1e3
                ),
                Err(error) => failure(&error),
            }
        }
        ("terminate", [bundle]) => match driver.terminate(udid, bundle) {
            Ok(ended) => format!("{{\"ok\":true,\"pids\":{:?}}}", ended.pids),
            Err(error) => failure(&error),
        },
        ("running", [bundle]) => match driver.running(udid, bundle) {
            Ok(Some(pid)) => format!("{{\"ok\":true,\"pid\":{pid}}}"),
            Ok(None) => "{\"ok\":true,\"pid\":null}".to_owned(),
            Err(error) => failure(&error),
        },
        ("swipe", values) => match numbers(values, 5) {
            Ok(v) => {
                let swipe = Swipe::new(
                    Point::new(v[0], v[1]),
                    Point::new(v[2], v[3]),
                    Duration::from_millis(v[4] as u64),
                );
                match driver.swipe(udid, &swipe) {
                    Ok(dispatch) => dispatched(&dispatch),
                    Err(error) => failure(&error),
                }
            }
            Err(reason) => usage(&reason),
        },
        ("tap", values) => match numbers(values, 2) {
            Ok(v) => match driver.tap(udid, Point::new(v[0], v[1])) {
                Ok(dispatch) => dispatched(&dispatch),
                Err(error) => failure(&error),
            },
            Err(reason) => usage(&reason),
        },
        ("button", [name]) => {
            let button = match *name {
                "home" => Button::Home,
                "lock" => Button::Lock,
                other => return usage(&format!("button {other:?}: home or lock")),
            };
            match driver.button(udid, button) {
                Ok(dispatch) => dispatched(&dispatch),
                Err(error) => failure(&error),
            }
        }
        ("screenshot", [path]) => {
            let options = ScreenshotOptions {
                format: ImageFormat::Png,
                ..ScreenshotOptions::default()
            };
            match driver.screenshot(udid, &options) {
                Ok(shot) => match std::fs::write(path, &shot.data) {
                    Ok(()) => format!(
                        "{{\"ok\":true,\"width\":{},\"height\":{},\"elapsed_ms\":{:.1}}}",
                        shot.width,
                        shot.height,
                        shot.elapsed.as_secs_f64() * 1e3
                    ),
                    Err(error) => usage(&format!("writing {path}: {error}")),
                },
                Err(error) => failure(&error),
            }
        }
        _ => usage(&format!("unknown command {line:?}")),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, mode, udid] = args.as_slice() else {
        eprintln!("usage: hostctl serve <udid>");
        std::process::exit(2);
    };
    if mode != "serve" {
        eprintln!("usage: hostctl serve <udid>");
        std::process::exit(2);
    }
    let mut out = io::stdout().lock();
    let driver = match IosDriver::open() {
        Ok(driver) => driver,
        Err(error) => {
            let _ = writeln!(out, "{}", failure(&error));
            std::process::exit(1);
        }
    };
    match driver.connect(udid) {
        Ok(connected) => {
            let _ = writeln!(
                out,
                "{{\"ok\":true,\"ready\":true,\"ios\":\"{}\",\"model\":\"{}\"}}",
                escape(connected.device.ios_version.as_deref().unwrap_or("")),
                escape(connected.device.model.as_deref().unwrap_or(""))
            );
        }
        Err(error) => {
            let _ = writeln!(out, "{}", failure(&error));
            std::process::exit(1);
        }
    }
    let _ = out.flush();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line == "quit" {
            break;
        }
        let _ = writeln!(out, "{}", handle(&driver, udid, line));
        let _ = out.flush();
    }
    let _ = driver.reset_target(udid);
}
