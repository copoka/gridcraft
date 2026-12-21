//! The GridCraft live relay binary: one listener over [`gridcraft_collab_server::Server`], rooms
//! from `--room`, optional durable logs (`--store`) and `token` to mint a local cabinet JWT.
//!
//! `gridcraft-relay --listen 127.0.0.1:8787 --secret <text> --room demo [--store dir] [--max-journal 256] [--idle-ttl-ms 0]`
//! `gridcraft-relay token --secret <text> --room demo --role edit --sub ann [--sid s-ann] [--ttl-sec 3600]`
//!
//! The secret also comes from `GRIDCRAFT_RELAY_SECRET`; a token is never printed in a log line.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use craft_live::{DocumentId, Role};
use gridcraft_collab_server::{Claims, LiveRelay, Rooms, Server, auth};

const USAGE: &str = "usage: gridcraft-relay [--listen addr] --secret <text> --room <id>... [--store dir] [--max-journal n] [--idle-ttl-ms n]\n       gridcraft-relay token --secret <text> --room <id> --role edit|comment|view --sub <name> [--sid <sid>] [--ttl-sec n]";

struct Options {
    listen: String,
    secret: Option<String>,
    rooms: Vec<String>,
    store: Option<PathBuf>,
    max_journal: usize,
    idle_ttl_ms: u64,
    token: bool,
    role: Role,
    sub: String,
    sid: Option<String>,
    ttl_sec: u64,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let token = args.first().is_some_and(|arg| arg == "token");
    let mut options = Options {
        listen: "127.0.0.1:8787".to_owned(),
        secret: std::env::var("GRIDCRAFT_RELAY_SECRET").ok(),
        rooms: Vec::new(),
        store: None,
        max_journal: 256,
        idle_ttl_ms: 0,
        token,
        role: Role::Edit,
        sub: String::new(),
        sid: None,
        ttl_sec: 3600,
    };
    let mut index = usize::from(token);
    while index < args.len() {
        let flag = args[index].as_str();
        let take = |index: &mut usize| -> Result<String, String> {
            *index += 1;
            args.get(*index).cloned().ok_or_else(|| format!("`{flag}` needs a value"))
        };
        match flag {
            "--listen" => options.listen = take(&mut index)?,
            "--secret" => options.secret = Some(take(&mut index)?),
            "--room" => options.rooms.push(take(&mut index)?),
            "--store" => options.store = Some(PathBuf::from(take(&mut index)?)),
            "--max-journal" => options.max_journal = take(&mut index)?.parse().map_err(|_| "--max-journal is a number".to_owned())?,
            "--idle-ttl-ms" => options.idle_ttl_ms = take(&mut index)?.parse().map_err(|_| "--idle-ttl-ms is a number".to_owned())?,
            "--role" => {
                options.role = match take(&mut index)?.as_str() {
                    "edit" => Role::Edit,
                    "comment" => Role::Comment,
                    "view" => Role::View,
                    other => return Err(format!("unknown role `{other}`")),
                };
            }
            "--sub" => options.sub = take(&mut index)?,
            "--sid" => options.sid = Some(take(&mut index)?),
            "--ttl-sec" => options.ttl_sec = take(&mut index)?.parse().map_err(|_| "--ttl-sec is a number".to_owned())?,
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown option `{other}`")),
        }
        index += 1;
    }
    if options.secret.as_deref().is_none_or(str::is_empty) {
        return Err("--secret or GRIDCRAFT_RELAY_SECRET is required".to_owned());
    }
    if options.token && (options.rooms.len() != 1 || options.sub.trim().is_empty()) {
        return Err("token needs exactly one --room and --sub".to_owned());
    }
    if !options.token && options.rooms.is_empty() {
        options.rooms.push("default".to_owned());
    }
    Ok(options)
}

#[allow(clippy::disallowed_methods, reason = "the relay binary is native-only; JWT `exp` needs the wall clock")]
fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

fn mint(options: &Options) -> Result<String, String> {
    let secret = options.secret.as_deref().unwrap_or_default();
    let exp = if options.ttl_sec == 0 { u64::MAX } else { now_seconds().saturating_add(options.ttl_sec) };
    let claims = Claims {
        sub: options.sub.clone(),
        app: auth::APP.to_owned(),
        doc: options.rooms[0].clone(),
        role: options.role,
        sid: options.sid.clone().unwrap_or_else(|| format!("sid-{}", options.sub)),
        exp,
    };
    auth::sign(&claims, secret.as_bytes()).map_err(|error| error.to_string())
}

fn serve(options: &Options) -> Result<(), String> {
    let mut rooms = Rooms::new();
    for id in &options.rooms {
        let document = DocumentId::new(id.clone());
        let relay = match &options.store {
            Some(dir) => LiveRelay::open(dir.join(format!("{id}.log")), document.clone(), options.max_journal),
            None => Ok(LiveRelay::new(document.clone(), options.max_journal)),
        }
        .map_err(|error| format!("room `{id}` did not open: {error}"))?;
        rooms.insert(id.clone(), Arc::new(relay));
    }
    if options.idle_ttl_ms > 0 {
        rooms = rooms.with_idle_ttl(options.idle_ttl_ms);
    }
    let secret = options.secret.clone().unwrap_or_default().into_bytes();
    let server = Server::serve_rooms_on(options.listen.as_str(), rooms, secret).map_err(|error| format!("the listener did not bind: {error}"))?;
    eprintln!("gridcraft-relay listening on {} rooms: {}", server.url(), options.rooms.join(", "));
    loop {
        std::thread::park();
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&args) {
        Ok(options) => options,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("gridcraft-relay: {message}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = if options.token { mint(&options) } else { serve(&options).map(|()| String::new()) };
    match result {
        Ok(text) => {
            if options.token {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("gridcraft-relay: {error}");
            ExitCode::FAILURE
        }
    }
}
