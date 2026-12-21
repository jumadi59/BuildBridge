//! Fake `iTMSTransporter` for tests.
//!
//! Prefix arguments (before `-m`): `--asc <base url>` and `--mode <mode>`.
//! Modes: `ok` (register the upload with the mock Apple server, exit 0),
//! `drop` (Apple receives it, but the tool exits 1 like a dropped connection),
//! `lost` (nothing reaches Apple, exit 1), `duplicate` (server answers 409),
//! `hang` (never finishes; for cancellation tests), `lost-once` (needs `--state-file`:
//! the first call behaves like `lost`, later calls like `ok`).
//!
//! Like the real tool it requires `-m upload`, `-assetFile`, `-apiKey`,
//! `-apiIssuer` and a key file `AuthKey_<apiKey>.p8` in `API_PRIVATE_KEYS_DIR`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::ExitCode;

fn fail(msg: &str) -> ExitCode {
    eprintln!("fake-transporter: {msg}");
    ExitCode::from(2)
}

fn ipa_info(path: &PathBuf) -> Result<(String, String, String), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open asset: {e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("asset is not a zip: {e}"))?;
    let name = (0..zip.len())
        .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.to_string()))
        .find(|n| n.starts_with("Payload/") && n.ends_with(".app/Info.plist"))
        .ok_or("no Info.plist in the IPA")?;
    let mut buf = Vec::new();
    zip.by_name(&name)
        .map_err(|e| e.to_string())?
        .take(1 << 20)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    let value = plist::Value::from_reader(std::io::Cursor::new(buf)).map_err(|e| e.to_string())?;
    let d = value.as_dictionary().ok_or("Info.plist is not a dictionary")?;
    let get = |k: &str| {
        d.get(k)
            .and_then(|v| v.as_string())
            .map(str::to_string)
            .ok_or_else(|| format!("Info.plist lacks {k}"))
    };
    Ok((
        get("CFBundleIdentifier")?,
        get("CFBundleShortVersionString")?,
        get("CFBundleVersion")?,
    ))
}

fn post(base: &str, body: &str) -> Result<u16, String> {
    let hostport = base.strip_prefix("http://").ok_or("--asc must be an http:// URL")?;
    let mut s = TcpStream::connect(hostport).map_err(|e| format!("connect: {e}"))?;
    let req = format!(
        "POST /__admin/uploads HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut resp = String::new();
    s.read_to_string(&mut resp).map_err(|e| e.to_string())?;
    resp.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| "bad HTTP response".to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut asc, mut mode, mut state_file) = (String::new(), "ok".to_string(), String::new());
    let (mut method, mut asset, mut key, mut issuer) = (String::new(), String::new(), String::new(), String::new());
    let mut i = 0;
    while i < args.len() {
        let next = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--asc" => asc = next,
            "--mode" => mode = next,
            "--state-file" => state_file = next,
            "-m" => method = next,
            "-assetFile" => asset = next,
            "-apiKey" => key = next,
            "-apiIssuer" => issuer = next,
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    if method != "upload" || asset.is_empty() || key.is_empty() || issuer.is_empty() {
        return fail("usage: -m upload -assetFile <ipa> -apiKey <id> -apiIssuer <issuer>");
    }
    let Some(dir) = std::env::var_os("API_PRIVATE_KEYS_DIR") else {
        return fail("API_PRIVATE_KEYS_DIR is not set");
    };
    let key_file = PathBuf::from(dir).join(format!("AuthKey_{key}.p8"));
    match std::fs::read_to_string(&key_file) {
        Ok(k) if k.contains("PRIVATE KEY") => {}
        Ok(_) => return fail("API key file is not a PEM private key"),
        Err(e) => return fail(&format!("cannot read AuthKey_{key}.p8: {e}")),
    }
    let (bundle, version, build) = match ipa_info(&PathBuf::from(&asset)) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    println!("fake-transporter: uploading {bundle} {version} ({build})");
    if mode == "lost-once" {
        // First call loses the upload, later calls succeed.
        let first = !state_file.is_empty() && !std::path::Path::new(&state_file).exists();
        if first {
            let _ = std::fs::write(&state_file, b"seen");
        }
        mode = if first { "lost".into() } else { "ok".into() };
    }
    let body = format!(r#"{{"bundleId":"{bundle}","version":"{version}","build":"{build}"}}"#);
    match mode.as_str() {
        "hang" => {
            std::thread::sleep(std::time::Duration::from_secs(600));
            ExitCode::SUCCESS
        }
        "lost" => {
            eprintln!("fake-transporter: connection reset by peer");
            ExitCode::from(1)
        }
        "ok" | "drop" | "duplicate" => match post(&asc, &body) {
            Ok(201) if mode == "ok" => {
                println!("fake-transporter: upload succeeded");
                ExitCode::SUCCESS
            }
            Ok(201) => {
                eprintln!("fake-transporter: connection dropped after upload");
                ExitCode::from(1)
            }
            Ok(409) => {
                eprintln!("fake-transporter: ERROR ITMS-4238: redundant binary upload");
                ExitCode::from(1)
            }
            Ok(code) => fail(&format!("server answered {code}")),
            Err(e) => fail(&e),
        },
        other => fail(&format!("unknown mode {other}")),
    }
}
