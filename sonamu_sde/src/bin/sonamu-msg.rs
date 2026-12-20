//! Talks to the running Sonamu (fails if it isn't running, so eg xdg-open can try another):
//! - `sonamu-msg open file_manager ~/Documents` opens an applet (see `assets/sonamu-file-manager.desktop`)
//! - `sonamu-msg open-file <path>` opens a file with what opens it (setting `open_with`, Sonamu's own applets, the
//!   xdg default; see `assets/sonamu-open.desktop`)
//! - `sonamu-msg eval '<luau>'` (`-`: from stdin) runs Luau like the buffer line: `print`s to stderr, the result as
//!   JSON on stdout (one value as is, several as an array), an error to stderr with exit code 1;
//!   `--max read|modify|destructive|spawn` refuses commands above that effect (eg for an agent)
//! - `sonamu-msg subscribe [event...]` prints `events.on` events (all if none named) as JSON lines,
//!   `{"event": .., "args": [..]}`, until killed

use sonamu_common::{
    command::Effect,
    msg::{EvalReply, Message, SOCKET_ENV},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "usage: sonamu-msg open <applet> [args...] | sonamu-msg open-file <path> | sonamu-msg eval [--max <read|modify|destructive|spawn>] <luau | -> | \
                     sonamu-msg subscribe [event...]";

fn main() -> ExitCode {
    // messages are text (`std::env::args` would panic)
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("sonamu-msg: arguments must be UTF-8");
        return ExitCode::FAILURE;
    };
    let mut args = args.into_iter();
    let message = match (args.next().as_deref(), args.next()) {
        (Some("open"), Some(applet)) => Message::Open {
            applet,
            args: args.map(absolute_if_path).collect(),
        },
        (Some("open-file"), Some(file)) if args.len() == 0 => {
            Message::OpenFile(absolute_if_path(file))
        }
        (Some("subscribe"), first) => Message::Subscribe(first.into_iter().chain(args).collect()),
        (Some("eval"), Some(first)) => {
            let (max, code) = if first == "--max" {
                let max = args.next().as_deref().and_then(Effect::from_name);
                let (Some(max), Some(code)) = (max, args.next()) else {
                    eprintln!("{USAGE}");
                    return ExitCode::FAILURE;
                };
                (max, code)
            } else {
                (Effect::Spawn, first)
            };
            if args.next().is_some() {
                eprintln!("{USAGE}");
                return ExitCode::FAILURE;
            }
            let code = if code == "-" {
                let mut code = String::new();
                if let Err(err) = std::io::stdin().read_to_string(&mut code) {
                    eprintln!("Couldn't read stdin: {err}");
                    return ExitCode::FAILURE;
                }
                code
            } else {
                code
            };
            Message::Eval { code, max }
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let result = send(&message).and_then(|stream| match message {
        Message::Eval { .. } | Message::OpenFile(_) => print_replies(stream),
        Message::Subscribe(_) => print_events(stream),
        Message::Open { .. } => Ok(true),
    });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("Couldn't reach Sonamu: {err}");
            ExitCode::FAILURE
        }
    }
}

fn send(message: &Message) -> std::io::Result<UnixStream> {
    let path = std::env::var_os(SOCKET_ENV)
        .ok_or_else(|| std::io::Error::other(format!("{SOCKET_ENV} isn't set")))?;
    let mut stream = UnixStream::connect(path)?;
    stream.write_all(&message.encode())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(stream)
}

/// `Message::Eval`'s answer; whether it succeeded
fn print_replies(stream: UnixStream) -> std::io::Result<bool> {
    for line in BufReader::new(stream).lines() {
        let line = line?;
        // keepalives
        if line.is_empty() {
            continue;
        }
        let reply: EvalReply = serde_json::from_str(&line).map_err(std::io::Error::other)?;
        match reply {
            EvalReply::Print(text) => eprintln!("{text}"),
            EvalReply::Done(Ok(mut values)) => {
                let shown = match values.len() {
                    0 => return Ok(true),
                    1 => values.remove(0),
                    _ => serde_json::Value::Array(values),
                };
                println!("{shown}");
                return Ok(true);
            }
            EvalReply::Done(Err(err)) => {
                eprintln!("{err}");
                return Ok(false);
            }
        }
    }
    Err(std::io::Error::other("Sonamu hung up"))
}

/// `Message::Subscribe`'s lines, as they come; returns when Sonamu hangs up
fn print_events(stream: UnixStream) -> std::io::Result<bool> {
    let mut stdout = std::io::stdout();
    for line in BufReader::new(stream).lines() {
        let line = line?;
        // keepalives
        if line.is_empty() {
            continue;
        }
        writeln!(stdout, "{line}")?;
        stdout.flush()?;
    }
    Ok(true)
}

/// Sonamu runs in another directory, so relative paths that exist here are made absolute
fn absolute_if_path(arg: String) -> String {
    let path = Path::new(&arg);
    if path.is_relative()
        && path.exists()
        && let Ok(path) = std::path::absolute(path)
    {
        return path.to_string_lossy().into_owned();
    }
    arg
}
