#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

/// The currently running job's child, if any. `graceful` jobs (ps5-dump-forge) are stopped
/// with SIGTERM so they can delete their half-written `.part`; the extractors are killed.
struct Job { child: Child, graceful: bool }
struct Running(Arc<Mutex<Option<Job>>>);

/// A .app launched from Finder has a minimal PATH, so the usual Homebrew /
/// MacPorts locations are checked explicitly before falling back to `which`.
fn find_bin(names: &[&str]) -> Option<PathBuf> {
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
        for n in names {
            let p = Path::new(dir).join(n);
            if p.is_file() { return Some(p); }
        }
    }
    for n in names {
        if let Ok(out) = Command::new("/usr/bin/which").arg(n).output() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() { return Some(PathBuf::from(s)); }
        }
    }
    None
}

fn seven_zip() -> Option<PathBuf> { find_bin(&["7zz", "7z"]) }
fn unrar() -> Option<PathBuf> { find_bin(&["unrar"]) }

enum Tool { SevenZip(PathBuf), Unrar(PathBuf) }

/// RAR archives go to RARLAB's unrar when it is installed: 7-Zip's RAR decoder
/// rejects some newer RAR5/RAR7 compression variants with "Unsupported Method".
fn pick_tool(archive: &str) -> Result<Tool, String> {
    let is_rar = archive.to_lowercase().ends_with(".rar");
    if is_rar {
        if let Some(p) = unrar() { return Ok(Tool::Unrar(p)); }
    }
    if let Some(p) = seven_zip() { return Ok(Tool::SevenZip(p)); }
    if let Some(p) = unrar() { return Ok(Tool::Unrar(p)); }
    Err("No extractor found. Install 7-Zip with:  brew install sevenzip   (and RARLAB's unrar for .rar files)".into())
}

/// Turn tool output into a one-line human message.
fn friendly(raw: &str) -> String {
    let r = raw.to_lowercase();
    if r.contains("wrong password") || r.contains("cannot open encrypted archive") || r.contains("password is incorrect") {
        return "Wrong password.".into();
    }
    // 7-Zip asked for a password and got none: the file names are encrypted too.
    if r.contains("enter password") {
        return "This archive needs a password. Enter it above, then click Check to list the contents.".into();
    }
    if r.contains("unsupported method") {
        return "7-Zip cannot decode this archive's compression. For RAR files install RARLAB's unrar (https://www.rarlab.com/download.htm) into /opt/homebrew/bin and try again.".into();
    }
    if r.contains("missing volume") || r.contains("unexpected end of archive") || r.contains("cannot find volume") || r.contains("next volume") {
        return "A volume is missing or incomplete. Check that every part finished downloading and that the parts are numbered consistently (part01, part02, ...).".into();
    }
    if r.contains("checksum error") || r.contains("crc failed") {
        return "Checksum error: the password is wrong or a part is damaged.".into();
    }
    if r.contains("can not open the file as archive") || r.contains("cannot open the file as archive") || r.contains("is not rar archive") {
        return "This file is not a recognised archive, or the first part is incomplete.".into();
    }
    if r.contains("not enough space") || r.contains("no space left") || r.contains("write error") {
        return "The disk ran out of space or refused the write.".into();
    }
    let tail: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let n = tail.len();
    let keep = if n > 4 { &tail[n - 4..] } else { &tail[..] };
    let msg = keep.join(" | ").trim().to_string();
    if msg.is_empty() { "The extractor failed without a message.".into() } else { msg }
}

fn parse_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let p = format!("{} = ", key);
    line.strip_prefix(p.as_str()).map(|v| v.trim())
}

/// "   Name: foo" -> Some("foo")   (unrar `lt` style)
fn parse_colon<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let t = line.trim_start();
    let p = format!("{}: ", key);
    t.strip_prefix(p.as_str()).map(|v| v.trim())
}

#[derive(Serialize)]
struct Probe {
    files: u64,
    folders: u64,
    unpacked: u64,
    packed: u64,
    volumes: u64,
    free: u64,
    tool: String,
    /// Every file: (path, unpacked size); folders are only counted.
    file_list: Vec<(String, u64)>,
}

/// What an archive holds, from the extractor's own listing.
#[derive(Default)]
struct Listing { folders: u64, packed: u64, volumes: u64, files: Vec<(String, u64)> }

/// Free bytes on the volume that will hold `dir` (walks up to an existing ancestor).
fn free_space(dir: &str) -> u64 {
    let mut p = PathBuf::from(dir);
    while !p.exists() {
        if !p.pop() { return 0; }
    }
    let out = match Command::new("/bin/df").arg("-k").arg(&p).output() {
        Ok(o) => o,
        Err(_) => return 0,
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let line = match text.lines().nth(1) { Some(l) => l, None => return 0 };
    let cols: Vec<&str> = line.split_whitespace().collect();
    // Filesystem 1024-blocks Used Available Capacity ...
    cols.get(3).and_then(|v| v.parse::<u64>().ok()).map(|kb| kb * 1024).unwrap_or(0)
}

fn run_capture(cmd: &mut Command) -> Result<(bool, String), String> {
    let out = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .output().map_err(|e| format!("Could not run the extractor: {}", e))?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

fn probe_7z(tool: &Path, archive: &str, password: &str) -> Result<Listing, String> {
    let mut cmd = Command::new(tool);
    cmd.arg("l").arg("-slt");
    if !password.is_empty() { cmd.arg(format!("-p{}", password)); }
    cmd.arg(archive);
    let (ok, text) = run_capture(&mut cmd)?;
    if !ok { return Err(friendly(&text)); }
    Ok(parse_7z(&text))
}

/// `7zz l -slt`: "Key = value" blocks after a line of dashes, one block per entry.
fn parse_7z(text: &str) -> Listing {
    let mut in_entries = false;
    let mut volumes = 1u64;
    let mut l = Listing::default();
    let (mut name, mut cur_size, mut cur_packed, mut cur_dir) = (None::<String>, 0u64, 0u64, false);
    let mut flush = |name: &mut Option<String>, size: &mut u64, pk: &mut u64, dir: &mut bool| {
        if let Some(n) = name.take() {
            if *dir { l.folders += 1; } else { l.packed += *pk; l.files.push((n, *size)); }
        }
        *size = 0; *pk = 0; *dir = false;
    };
    for line in text.lines() {
        let line = line.trim_end();
        if !in_entries {
            if line.starts_with("----------") { in_entries = true; continue; }
            if let Some(v) = parse_kv(line, "Volumes") { volumes = v.parse().unwrap_or(1); }
            continue;
        }
        if line.is_empty() { flush(&mut name, &mut cur_size, &mut cur_packed, &mut cur_dir); continue; }
        if let Some(v) = parse_kv(line, "Path") {
            flush(&mut name, &mut cur_size, &mut cur_packed, &mut cur_dir);
            name = Some(v.to_string());
        } else if let Some(v) = parse_kv(line, "Size") {
            cur_size = v.parse().unwrap_or(0);
        } else if let Some(v) = parse_kv(line, "Packed Size") {
            cur_packed = v.parse().unwrap_or(0);
        } else if let Some(v) = parse_kv(line, "Folder") {
            if v == "+" { cur_dir = true; }
        } else if let Some(v) = parse_kv(line, "Attributes") {
            if v.starts_with('D') { cur_dir = true; }
        }
    }
    flush(&mut name, &mut cur_size, &mut cur_packed, &mut cur_dir);
    l.volumes = volumes;
    l
}

fn probe_unrar(tool: &Path, archive: &str, password: &str) -> Result<Listing, String> {
    let mut cmd = Command::new(tool);
    cmd.arg("lt").arg("-v").arg("-idp");
    cmd.arg(if password.is_empty() { "-p-".to_string() } else { format!("-p{}", password) });
    cmd.arg(archive);
    let (ok, text) = run_capture(&mut cmd)?;
    if !ok { return Err(friendly(&text)); }
    Ok(parse_unrar(&text))
}

/// `unrar lt -v`: "Key: value" blocks, listed volume by volume.
fn parse_unrar(text: &str) -> Listing {
    // A file that spans two volumes is listed under both; dedupe by name.
    let mut seen: HashMap<String, (bool, u64, u64)> = HashMap::new();
    let mut volumes = 0u64;
    let (mut name, mut is_dir, mut size, mut packed) = (String::new(), false, 0u64, 0u64);
    let mut flush = |name: &mut String, is_dir: &mut bool, size: &mut u64, packed: &mut u64| {
        if !name.is_empty() {
            let e = seen.entry(name.clone()).or_insert((*is_dir, 0, 0));
            e.0 = *is_dir;
            if *size > e.1 { e.1 = *size; }
            e.2 += *packed;
        }
        name.clear(); *is_dir = false; *size = 0; *packed = 0;
    };
    for line in text.lines() {
        if line.starts_with("Archive: ") { volumes += 1; continue; }
        if let Some(v) = parse_colon(line, "Name") {
            flush(&mut name, &mut is_dir, &mut size, &mut packed);
            name = v.to_string();
        } else if let Some(v) = parse_colon(line, "Type") {
            is_dir = v.starts_with("Dir");
        } else if let Some(v) = parse_colon(line, "Size") {
            size = v.parse().unwrap_or(0);
        } else if let Some(v) = parse_colon(line, "Packed size") {
            packed = v.parse().unwrap_or(0);
        }
    }
    flush(&mut name, &mut is_dir, &mut size, &mut packed);
    let mut l = Listing { volumes: volumes.max(1), ..Default::default() };
    for (n, (d, s, p)) in seen {
        if d { l.folders += 1; } else { l.packed += p; l.files.push((n, s)); }
    }
    l
}

#[tauri::command]
fn probe(archive: String, password: String, out_dir: String) -> Result<Probe, String> {
    if !Path::new(&archive).is_file() {
        return Err("Archive file not found.".into());
    }
    let (r, tool) = match pick_tool(&archive)? {
        Tool::SevenZip(p) => (probe_7z(&p, &archive, &password)?, format!("7-Zip ({})", p.display())),
        Tool::Unrar(p) => (probe_unrar(&p, &archive, &password)?, format!("unrar ({})", p.display())),
    };
    Ok(Probe {
        files: r.files.len() as u64, folders: r.folders, unpacked: r.files.iter().map(|f| f.1).sum(),
        packed: r.packed, volumes: r.volumes, free: free_space(&out_dir), tool, file_list: r.files,
    })
}

/// Read one chunk terminated by \n, \r or backspace (both tools redraw their
/// percent counter with backspaces), appending to `out`. Returns 0 only at EOF.
fn read_chunk<R: BufRead>(r: &mut R, out: &mut Vec<u8>) -> usize {
    let mut total = 0;
    loop {
        let (done, used) = {
            let avail = match r.fill_buf() { Ok(b) => b, Err(_) => return total };
            if avail.is_empty() { return total; }
            match avail.iter().position(|&b| b == b'\n' || b == b'\r' || b == 0x08) {
                Some(i) => { out.extend_from_slice(&avail[..i]); (true, i + 1) }
                None => { out.extend_from_slice(avail); (false, avail.len()) }
            }
        };
        r.consume(used);
        total += used;
        if done { return total; }
    }
}

/// "  42% 17 - some/file"  ->  Some(42)
fn parse_percent(line: &str) -> Option<i64> {
    let t = line.trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { return None; }
    if t[digits.len()..].starts_with('%') { digits.parse().ok() } else { None }
}

#[tauri::command]
fn extract(app: AppHandle, state: State<Running>, archive: String, password: String, out_dir: String) -> Result<(), String> {
    if state.0.lock().unwrap().is_some() {
        return Err("An extraction is already running.".into());
    }
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("Cannot create the output folder: {}", e))?;

    let mut cmd = match pick_tool(&archive)? {
        Tool::SevenZip(p) => {
            let mut c = Command::new(p);
            c.arg("x").arg("-y").arg("-bsp1").arg("-bso1").arg("-bse1");
            if !password.is_empty() { c.arg(format!("-p{}", password)); }
            c.arg(format!("-o{}", out_dir)).arg(&archive);
            c
        }
        Tool::Unrar(p) => {
            let mut c = Command::new(p);
            c.arg("x").arg("-y").arg("-o+");
            c.arg(if password.is_empty() { "-p-".to_string() } else { format!("-p{}", password) });
            let mut dest = out_dir.clone();
            if !dest.ends_with('/') { dest.push('/'); }
            c.arg(&archive).arg(dest);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("Could not start the extractor: {}", e))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    *state.0.lock().unwrap() = Some(Job { child, graceful: false });

    let err_buf = Arc::new(Mutex::new(String::new()));
    let eb = err_buf.clone();
    std::thread::spawn(move || {
        let mut s = String::new();
        let mut r = stderr;
        let _ = r.read_to_string(&mut s);
        *eb.lock().unwrap() = s;
    });

    let running = state.0.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf: Vec<u8> = Vec::new();
        let mut last_pct: i64 = -1;
        let mut tail: Vec<String> = Vec::new();
        loop {
            buf.clear();
            if read_chunk(&mut reader, &mut buf) == 0 { break; }
            let line = String::from_utf8_lossy(&buf).trim().to_string();
            if line.is_empty() { continue; }
            match parse_percent(&line) {
                Some(p) => {
                    if p != last_pct {
                        last_pct = p;
                        let _ = app.emit("progress", serde_json::json!({ "percent": p, "line": line }));
                    }
                }
                None => {
                    tail.push(line.clone());
                    if tail.len() > 200 { tail.remove(0); }
                    let _ = app.emit("log", line);
                }
            }
        }
        let mut job = running.lock().unwrap().take();
        let code = match job.as_mut().map(|j| j.child.wait()) {
            Some(Ok(s)) => s.code().unwrap_or(-1),
            _ => -1,
        };
        let stderr_text = err_buf.lock().unwrap().clone();
        let message = if code == 0 { String::new() } else { friendly(&format!("{}\n{}", tail.join("\n"), stderr_text)) };
        let _ = app.emit("done", serde_json::json!({
            "ok": code == 0,
            "code": code,
            "message": message,
            "stderr": stderr_text,
        }));
    });
    Ok(())
}

#[tauri::command]
fn cancel(state: State<Running>) -> Result<(), String> {
    if let Some(j) = state.0.lock().unwrap().as_mut() {
        if j.graceful {
            // Forge cancels the job and removes its .part on SIGTERM (a second one quits at once).
            Command::new("/bin/kill").arg("-TERM").arg(j.child.id().to_string())
                .status().map_err(|e| e.to_string())?;
        } else {
            j.child.kill().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    // A file is selected in Finder; a folder is opened.
    let mut cmd = Command::new("/usr/bin/open");
    if Path::new(&path).is_file() { cmd.arg("-R"); }
    cmd.arg(&path).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn free_bytes(path: String) -> u64 { free_space(&path) }

/// "dir", "file" or "missing": lets the UI switch to FPKG mode when a folder is dropped.
#[tauri::command]
fn path_kind(path: String) -> String {
    let p = Path::new(&path);
    if p.is_dir() { "dir".into() } else if p.is_file() { "file".into() } else { "missing".into() }
}

#[tauri::command]
fn tool_path() -> Result<String, String> {
    let mut parts = Vec::new();
    if let Some(p) = seven_zip() { parts.push(format!("7zz: {}", p.display())); }
    if let Some(p) = unrar() { parts.push(format!("unrar: {}", p.display())); }
    if parts.is_empty() {
        return Err("No extractor found. Install with:  brew install sevenzip".into());
    }
    Ok(parts.join("   ·   "))
}

// ---------------------------------------------------------------------------------------------
// PS5 FPKG: a game folder, or a .zip / .7z / .rar holding one, packed into a debug FPKG (.pkg)
// by ps5-dump-forge (https://github.com/quer3q/ps5-dump-forge, GPL-3.0). Forge reads an archive
// in place, so nothing is extracted to disk first. Its `convert` prints one JSON event per line:
//   {"kind":"stages"|"progress"|"log"|"done", ...}   (core/src/lib.rs `Event`)
// ---------------------------------------------------------------------------------------------

const FORGE_MISSING: &str = "ps5-dump-forge not found. Download the macOS zip from https://github.com/quer3q/ps5-dump-forge/releases and copy its ps5-dump-forge file into /opt/homebrew/bin (or ~/.local/bin).";

/// Bundled next to Unpack's own executable first, then the usual bin folders.
fn forge() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("ps5-dump-forge");
            if p.is_file() { return Some(p); }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for d in [".local/bin", "bin"] {
            let p = Path::new(&home).join(d).join("ps5-dump-forge");
            if p.is_file() { return Some(p); }
        }
    }
    find_bin(&["ps5-dump-forge"])
}

#[tauri::command]
fn forge_path() -> Result<String, String> {
    forge().map(|p| format!("ps5-dump-forge: {}", p.display())).ok_or_else(|| FORGE_MISSING.into())
}

/// Run forge with `password` (may be empty) on stdin; never on the command line.
fn forge_capture(args: &[&std::ffi::OsStr], password: &str) -> Result<(bool, String, String), String> {
    use std::io::Write;
    let tool = forge().ok_or(FORGE_MISSING)?;
    let mut child = Command::new(tool).args(args)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("Could not run ps5-dump-forge: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", password);
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into()))
}

/// Forge's stderr is "ps5-dump-forge: <message>"; keep the message.
fn forge_message(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with("usage:")).collect();
    let msg = lines.iter().rev().take(3).rev().map(|l| l.trim_start_matches("ps5-dump-forge: ")).collect::<Vec<_>>().join(" | ");
    if msg.is_empty() { "ps5-dump-forge failed without a message.".into() } else { msg }
}

#[derive(Serialize)]
struct FpkgProbe {
    kind: String,
    describe: String,
    title: String,
    title_id: String,
    content_id: String,
    version: String,
    firmware: String,
    files: u64,
    bytes: u64,
    additional_content: bool,
    patch: bool,
    unsigned: u64,
    dlcs: u64,
    findings: Vec<String>,
    free: u64,
    /// Where the .pkg goes when `out_dir` is the source's own folder: forge names it.
    default_dir: String,
    tool: String,
    // For the viewer:
    sdk: String,
    /// `sce_sys/icon0.png` as a data: URL, when forge found a small one.
    cover: String,
    /// Format facts (FIH, layout, sizes...), one per line.
    details: Vec<String>,
    /// Every file: (path, size). Only filled when asked (`with_files`).
    file_list: Vec<(String, u64)>,
    /// The source file's own size (the .pkg on disk); 0 for a folder.
    package_bytes: u64,
    backport_firmware: String,
}

/// The folder forge writes into when no `-o` is given: the one holding the source.
fn source_parent(source: &str) -> String {
    Path::new(source.trim_end_matches('/')).parent().map(|p| p.display().to_string()).unwrap_or_default()
}

/// Forge reads PS5 debug packages only; say plainly what anything else is.
fn pkg_refusal(source: &str) -> Option<String> {
    let mut head = [0u8; 0x80];
    let mut f = std::fs::File::open(source).ok()?;
    if f.read(&mut head).ok()? < 0x64 { return None; }
    if &head[..4] == b"\x7FCNT" {
        let cid: String = head[0x40..0x64].iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
        let kind = if head[4] & 0x80 != 0 { "retail-signed" } else { "fake (debug)" };
        return Some(format!("This is a PS4 package ({}, content id {}). The viewer reads PS5 debug FPKGs only.", kind, cid));
    }
    if &head[..4] == b"\x7FFIH" && head[5] == 0x80 {
        return Some("This is a retail PS5 package (signed by Sony, encrypted). Only debug FPKGs can be opened; a retail package's files cannot be read without the console's keys.".into());
    }
    None
}

#[tauri::command]
fn fpkg_probe(source: String, password: String, out_dir: String, with_files: Option<bool>) -> Result<FpkgProbe, String> {
    if !Path::new(&source).exists() { return Err("Source not found.".into()); }
    if Path::new(&source).is_file() {
        if let Some(msg) = pkg_refusal(&source) { return Err(msg); }
    }
    let src = std::ffi::OsString::from(&source);
    let (ok, stdout, stderr) = forge_capture(&["inspect".as_ref(), src.as_os_str(), "--json".as_ref(), "--password-stdin".as_ref()], &password)?;
    if !ok { return Err(forge_message(&stderr)); }
    let v: serde_json::Value = serde_json::from_str(&stdout).map_err(|e| format!("Unexpected inspect output: {}", e))?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let n = |k: &str| v.get(k).and_then(|x| x.as_array()).map(|a| a.len() as u64).unwrap_or(0);
    let out = if out_dir.trim().is_empty() { source_parent(&source) } else { out_dir };
    Ok(FpkgProbe {
        kind: s("kind"),
        describe: s("describe"),
        title: s("title_name"),
        title_id: s("title_id"),
        content_id: s("content_id"),
        version: s("version"),
        firmware: s("firmware"),
        files: n("files"),
        bytes: v.get("total_bytes").and_then(|x| x.as_u64()).unwrap_or(0),
        additional_content: v.get("additional_content").and_then(|x| x.as_bool()).unwrap_or(false),
        patch: v.get("patch").and_then(|x| x.as_bool()).unwrap_or(false),
        unsigned: n("unsigned"),
        dlcs: n("dlcs"),
        findings: v.get("findings").and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect()).unwrap_or_default(),
        free: free_space(&out),
        default_dir: source_parent(&source),
        tool: forge().map(|p| p.display().to_string()).unwrap_or_default(),
        sdk: s("sdk"),
        cover: s("cover"),
        details: v.get("details").and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect()).unwrap_or_default(),
        file_list: if with_files.unwrap_or(false) {
            v.get("files").and_then(|x| x.as_array()).map(|a| a.iter().map(|f| (
                f.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string(),
                f.get("size").and_then(|z| z.as_u64()).unwrap_or(0),
            )).collect()).unwrap_or_default()
        } else { Vec::new() },
        package_bytes: std::fs::metadata(&source).ok().filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0),
        backport_firmware: s("backport_firmware"),
    })
}

/// `[Title]-[PPSA01234].pkg` in `dir`, like forge's own naming: the stem kept within the
/// 63 bytes ShadowMountPlus accepts, and `-2`, `-3`, ... instead of an existing file.
fn pkg_name(dir: &str, title: &str, title_id: &str) -> PathBuf { output_name(dir, title, title_id, ".pkg") }

fn output_name(dir: &str, title: &str, title_id: &str, ext: &str) -> PathBuf {
    let clean = |s: &str| s.chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { ' ' } else { c })
        .collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let (title, id) = (clean(title), clean(title_id));
    let mut stem = match (title.is_empty(), id.is_empty()) {
        (false, false) => {
            let room = 63usize.saturating_sub(id.len() + 5);
            let mut t = title.clone();
            while t.len() > room { t.pop(); }
            format!("[{}]-[{}]", t.trim_end(), id)
        }
        (true, false) => id,
        (false, true) => title,
        (true, true) => "game".into(),
    };
    while stem.len() > 63 { stem.pop(); }
    let mut p = Path::new(dir).join(format!("{}{}", stem, ext));
    let mut i = 2;
    while p.exists() {
        p = Path::new(dir).join(format!("{}-{}{}", stem, i, ext));
        i += 1;
    }
    p
}

/// What `convert --to` may write, and its file extension: "pkg" builds an FPKG, "exfat" an exFAT
/// image, "folder" is the viewer's Extract all (a .pkg back to a game folder).
fn target_ext(to: &str) -> Option<&'static str> {
    match to {
        "pkg" => Some(".pkg"),
        "exfat" => Some(".exfat"),
        "folder" => Some(""),
        _ => None,
    }
}

/// Forge's arguments for a conversion. Only a .pkg takes a Kraken level; without `output` forge
/// names the result itself, next to the source.
fn convert_args(source: &str, to: &str, kraken: &str, output: Option<&Path>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["convert".into(), source.into(), "--to".into(), to.into()];
    if to == "pkg" { args.extend(["--kraken".into(), kraken.into()]); }
    args.push("--password-stdin".into());
    if let Some(o) = output { args.extend(["-o".into(), o.into()]); }
    args
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn fpkg_build(app: AppHandle, state: State<Running>, source: String, password: String, out_dir: String,
              title: String, title_id: String, kraken: String, to: Option<String>) -> Result<(), String> {
    use std::io::Write;
    if state.0.lock().unwrap().is_some() {
        return Err("A job is already running.".into());
    }
    let tool = forge().ok_or(FORGE_MISSING)?;
    let to = to.unwrap_or_else(|| "pkg".into());
    let ext = target_ext(&to).ok_or("Unknown target.")?;
    if to == "pkg" && !["fast", "balanced", "smallest", "stored"].contains(&kraken.as_str()) {
        return Err("Unknown compression level.".into());
    }
    // In the source's own folder forge picks the name itself; elsewhere name it the same way.
    let dir = out_dir.trim().trim_end_matches('/').to_string();
    let mut output = None;
    if !dir.is_empty() && dir != source_parent(&source) {
        std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create the output folder: {}", e))?;
        output = Some(output_name(&dir, &title, &title_id, ext));
    }
    let mut cmd = Command::new(tool);
    cmd.args(convert_args(&source, &to, &kraken, output.as_deref()));
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("Could not start ps5-dump-forge: {}", e))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", password);
    }
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    *state.0.lock().unwrap() = Some(Job { child, graceful: true });

    let err_buf = Arc::new(Mutex::new(String::new()));
    let eb = err_buf.clone();
    let app_err = app.clone();
    std::thread::spawn(move || {
        // stderr: the source -> output line, the summary and failures; shown in the log as they come.
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            // ~50 "ok: fpkg verify: ..." lines per build: kept for errors, not shown.
            if !line.trim_start().starts_with("ok: fpkg verify:") {
                let _ = app_err.emit("log", line.trim_start_matches("ps5-dump-forge: ").to_string());
            }
            let mut b = eb.lock().unwrap();
            b.push_str(&line);
            b.push('\n');
        }
    });

    let running = state.0.clone();
    std::thread::spawn(move || {
        let result = pump_forge(BufReader::new(stdout), |name, payload| { let _ = app.emit(name, payload); });
        let mut job = running.lock().unwrap().take();
        let code = match job.as_mut().map(|j| j.child.wait()) {
            Some(Ok(s)) => s.code().unwrap_or(-1),
            _ => -1,
        };
        // stderr's reader may still be draining; give it a moment.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let stderr_text = err_buf.lock().unwrap().clone();
        let _ = app.emit("done", forge_done(code, result.as_ref(), &stderr_text));
    });
    Ok(())
}

/// Turns forge's JSON event lines into the UI's `progress` / `log` events; returns the `done`
/// event's `result` ({"Ok": report} or {"Err": message}) when one came.
fn pump_forge<R: BufRead>(stdout: R, emit: impl Fn(&str, serde_json::Value)) -> Option<serde_json::Value> {
    let mut last_pct: i64 = -1;
    let mut last_stage = String::new();
    let mut result = None;
    for line in stdout.lines().map_while(Result::ok) {
        let ev: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => { if !line.trim().is_empty() { emit("log", line.into()); } continue; }
        };
        match ev.get("kind").and_then(|k| k.as_str()) {
            Some("progress") => {
                let stage = ev.get("stage").and_then(|s| s.as_str()).unwrap_or("").to_string();
                let done = ev.get("done").and_then(|x| x.as_u64()).unwrap_or(0);
                let total = ev.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
                let pct = if total > 0 { ((done as f64 / total as f64) * 100.0).floor().min(100.0) as i64 } else { 0 };
                if stage != last_stage { emit("log", format!("· {}", stage).into()); }
                if pct != last_pct || stage != last_stage {
                    last_pct = pct;
                    last_stage = stage.clone();
                    emit("progress", serde_json::json!({ "percent": pct, "line": stage, "done": done, "total": total }));
                }
            }
            Some("log") => {
                if let Some(l) = ev.get("line").and_then(|s| s.as_str()) { emit("log", l.into()); }
            }
            Some("done") => { result = ev.get("result").cloned(); }
            _ => {}
        }
    }
    result
}

/// The UI's `done` payload: ok only with exit 0 and an `Ok` report.
fn forge_done(code: i32, result: Option<&serde_json::Value>, stderr_text: &str) -> serde_json::Value {
    let ok_report = result.and_then(|r| r.get("Ok"));
    let ok = code == 0 && ok_report.is_some();
    let output = ok_report.and_then(|r| r.get("output")).and_then(|o| o.as_str()).unwrap_or("");
    let message = if ok { String::new() } else {
        result.and_then(|r| r.get("Err")).and_then(|e| e.as_str()).map(String::from)
            .unwrap_or_else(|| forge_message(stderr_text))
    };
    serde_json::json!({
        "ok": ok, "code": code, "message": message, "stderr": stderr_text, "output": output,
        "bytes": ok_report.and_then(|r| r.get("bytes")).cloned(),
    })
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Running(Arc::new(Mutex::new(None))))
        .invoke_handler(tauri::generate_handler![probe, extract, cancel, reveal, path_kind, tool_path,
                                                 forge_path, fpkg_probe, fpkg_build, free_bytes])
        .run(tauri::generate_context!())
        .expect("error while running Unpack");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as M;

    /// A stand-in ps5-dump-forge speaking the real CLI's protocol (inspect --json; convert's
    /// JSON event lines; the password on stdin), installed where `forge()` looks first.
    const MOCK: &str = r#"#!/bin/bash
cmd=$1; src=$2; shift 2; out=""
while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift;; esac; shift; done
read -r pw
if [[ "$src" == *locked* && "$pw" != "secret" ]]; then echo "ps5-dump-forge: this archive needs a password" >&2; exit 1; fi
if [ "$cmd" = inspect ]; then
  echo '{"kind":"folder","describe":"game folder (12 files)","title_id":"PPSA01234","content_id":"UP0000-PPSA01234_00-GAME000000000000","additional_content":false,"title_name":"Mock Game","version":"01.000.000","firmware":"7.00","files":[{"path":"eboot.bin","size":10},{"path":"sce_sys/param.json","size":2}],"total_bytes":4096,"findings":["warning: something odd"],"unsigned":["eboot.bin"],"dlcs":[],"patch":false}'
  exit 0
fi
[ -z "$out" ] && out="$(dirname "$src")/[Mock Game]-[PPSA01234].pkg"
trap 'echo "{\"kind\":\"done\",\"job\":1,\"result\":{\"Err\":\"cancelled\"}}"; rm -f "$out.part"; exit 1' TERM
echo "ps5-dump-forge: $src -> $out" >&2
echo '{"kind":"stages","job":1,"stages":["scan","write","verify"]}'
echo '{"kind":"progress","job":1,"stage":"scan","done":0,"total":0}'
echo '{"kind":"log","job":1,"line":"signing 1 executable"}'
touch "$out.part"
for i in 1 2 3 4; do echo "{\"kind\":\"progress\",\"job\":1,\"stage\":\"write\",\"done\":$((i*25)),\"total\":100}"; [ -n "$SLOW" ] && sleep 1; done
if [[ "$src" == *bad* ]]; then echo '{"kind":"done","job":1,"result":{"Err":"preflight: eboot.bin missing"}}'; echo "ps5-dump-forge: failed: preflight: eboot.bin missing" >&2; rm -f "$out.part"; exit 1; fi
mv "$out.part" "$out"
echo "{\"kind\":\"done\",\"job\":1,\"result\":{\"Ok\":{\"output\":\"$out\",\"bytes\":3000,\"files\":12,\"checks\":[],\"verify\":{\"mode\":\"fast\",\"checked_bytes\":1,\"total_bytes\":1,\"samples\":1,\"seed\":1}}}}"
echo "ps5-dump-forge: wrote $out (12 files, 3000 bytes)" >&2
"#;

    static SETUP: M<()> = M::new(());

    fn setup() -> PathBuf {
        let _g = SETUP.lock().unwrap();
        let bin = std::env::current_exe().unwrap().parent().unwrap().join("ps5-dump-forge");
        std::fs::write(&bin, MOCK).unwrap();
        Command::new("/bin/chmod").arg("+x").arg(&bin).status().unwrap();
        let dir = std::env::temp_dir().join(format!("unpack-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("PPSA01234/sce_sys")).unwrap();
        dir
    }

    #[test]
    fn pkg_names_follow_forge() {
        let d = std::env::temp_dir().join(format!("unpack-names-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let ds = d.display().to_string();
        let p = pkg_name(&ds, "Astro: Bot/2", "PPSA01234");
        assert_eq!(p.file_name().unwrap(), "[Astro Bot 2]-[PPSA01234].pkg");
        std::fs::write(&p, b"").unwrap();
        assert_eq!(pkg_name(&ds, "Astro: Bot/2", "PPSA01234").file_name().unwrap(), "[Astro Bot 2]-[PPSA01234]-2.pkg");
        let long = pkg_name(&ds, &"X".repeat(200), "PPSA01234");
        let stem = long.file_stem().unwrap().to_str().unwrap();
        assert!(stem.len() <= 63 && stem.ends_with("-[PPSA01234]"), "{stem}");
        assert_eq!(pkg_name(&ds, "", "PPSA9").file_name().unwrap(), "PPSA9.pkg");
        assert_eq!(source_parent("/a/b/PPSA01234/"), "/a/b");
        assert_eq!(source_parent("/a/b/game.part1.rar"), "/a/b");
    }

    #[test]
    fn events_become_progress_and_result() {
        let lines = concat!(
            "{\"kind\":\"stages\",\"job\":1,\"stages\":[\"scan\",\"write\"]}\n",
            "{\"kind\":\"progress\",\"job\":1,\"stage\":\"scan\",\"done\":0,\"total\":0}\n",
            "{\"kind\":\"progress\",\"job\":1,\"stage\":\"write\",\"done\":1,\"total\":3}\n",
            "{\"kind\":\"progress\",\"job\":1,\"stage\":\"write\",\"done\":1,\"total\":3}\n",
            "not json\n",
            "{\"kind\":\"log\",\"job\":1,\"line\":\"hello\"}\n",
            "{\"kind\":\"progress\",\"job\":1,\"stage\":\"write\",\"done\":5,\"total\":3}\n",
            "{\"kind\":\"done\",\"job\":1,\"result\":{\"Ok\":{\"output\":\"/x/y.pkg\",\"bytes\":9}}}\n",
        );
        let seen = M::new(Vec::new());
        let r = pump_forge(lines.as_bytes(), |n, v| seen.lock().unwrap().push((n.to_string(), v)));
        let seen = seen.into_inner().unwrap();
        let pcts: Vec<i64> = seen.iter().filter(|(n, _)| n == "progress").map(|(_, v)| v["percent"].as_i64().unwrap()).collect();
        assert_eq!(pcts, vec![0, 33, 100], "duplicates dropped, capped at 100");
        let logs: Vec<String> = seen.iter().filter(|(n, _)| n == "log").map(|(_, v)| v.as_str().unwrap().to_string()).collect();
        assert_eq!(logs, vec!["· scan", "· write", "not json", "hello"]);
        let d = forge_done(0, r.as_ref(), "");
        assert_eq!(d["ok"], true);
        assert_eq!(d["output"], "/x/y.pkg");
        assert_eq!(d["bytes"], 9);
    }

    #[test]
    fn failures_carry_a_message() {
        let err = serde_json::json!({"Err": "cancelled"});
        let d = forge_done(1, Some(&err), "ps5-dump-forge: cancelling...");
        assert_eq!((d["ok"].as_bool(), d["message"].as_str()), (Some(false), Some("cancelled")));
        // No done event at all (crash, or a usage error): the stderr tail, prefix dropped.
        let d = forge_done(2, None, "ps5-dump-forge: unknown format \"pkgx\"\nusage: ps5-dump-forge inspect ...\n");
        assert_eq!(d["message"], "unknown format \"pkgx\"");
        // Exit 0 without an Ok report is not a success.
        assert_eq!(forge_done(0, None, "")["ok"], false);
    }

    #[test]
    fn probe_reads_inspect_json_and_password_goes_on_stdin() {
        let dir = setup();
        let src = dir.join("PPSA01234").display().to_string();
        let r = fpkg_probe(src.clone(), String::new(), String::new(), Some(true)).unwrap();
        assert_eq!(r.file_list, vec![("eboot.bin".to_string(), 10), ("sce_sys/param.json".to_string(), 2)]);
        assert_eq!(r.package_bytes, 0, "a folder has no package size");
        assert_eq!((r.title.as_str(), r.title_id.as_str(), r.version.as_str()), ("Mock Game", "PPSA01234", "01.000.000"));
        assert_eq!((r.files, r.bytes, r.unsigned, r.findings.len()), (2, 4096, 1, 1));
        assert_eq!(r.default_dir, dir.display().to_string());
        assert!(r.free > 0);

        let locked = dir.join("locked.rar");
        std::fs::write(&locked, b"x").unwrap();
        let e = fpkg_probe(locked.display().to_string(), "nope".into(), String::new(), None).err().unwrap();
        assert_eq!(e, "this archive needs a password");
        assert!(fpkg_probe(locked.display().to_string(), "secret".into(), String::new(), None).is_ok());
        assert!(fpkg_probe(dir.join("missing").display().to_string(), String::new(), String::new(), None).is_err());
    }

    #[test]
    fn convert_round_trip_through_the_cli() {
        let dir = setup();
        let src = dir.join("PPSA01234").display().to_string();
        let out = dir.join("out");
        let want = pkg_name(&out.display().to_string(), "Mock Game", "PPSA01234");
        std::fs::create_dir_all(&out).unwrap();
        let (ok, stdout, _) = forge_capture(&["convert".as_ref(), src.as_ref(), "--to".as_ref(), "pkg".as_ref(),
            "--password-stdin".as_ref(), "-o".as_ref(), want.as_os_str()], "").unwrap();
        assert!(ok);
        let r = pump_forge(stdout.as_bytes(), |_, _| {});
        let d = forge_done(0, r.as_ref(), "");
        assert_eq!(d["output"].as_str().unwrap(), want.display().to_string());
        assert!(want.is_file());
    }

    #[test]
    fn archive_listings_keep_names_and_sizes() {
        let l = parse_7z("Path = /a/x.zip\nType = zip\nVolumes = 2\n\n----------\nPath = docs\nFolder = +\nSize = 0\n\n\
            Path = docs/a = b.txt\nFolder = -\nSize = 10\nPacked Size = 4\n\nPath = empty\nSize = \nPacked Size = \n");
        assert_eq!(l.files, vec![("docs/a = b.txt".to_string(), 10), ("empty".to_string(), 0)]);
        assert_eq!((l.folders, l.packed, l.volumes), (1, 4, 2));

        // big.bin spans both volumes: one file, its packed parts added up.
        let mut l = parse_unrar("Archive: x.part1.rar\n\n        Name: d\n        Type: Directory\n\n        Name: big.bin\n        Type: File\n        Size: 100\n Packed size: 30\n\n\
            Archive: x.part2.rar\n\n        Name: big.bin\n        Type: File\n        Size: 100\n Packed size: 20\n\n        Name: d/s.txt\n        Type: File\n        Size: 5\n Packed size: 5\n");
        l.files.sort();
        assert_eq!(l.files, vec![("big.bin".to_string(), 100), ("d/s.txt".to_string(), 5)]);
        assert_eq!((l.folders, l.packed, l.volumes), (1, 55, 2));
        assert!(friendly("Listing archive: x.7z\n\nEnter password:\n\nBreak signaled").starts_with("This archive needs a password"));
    }

    #[test]
    fn exfat_target_has_its_own_name_and_no_kraken_level() {
        assert_eq!((target_ext("pkg"), target_ext("exfat"), target_ext("folder")), (Some(".pkg"), Some(".exfat"), Some("")));
        assert_eq!(target_ext("ffpkg"), None);
        let out = output_name("/nowhere", "Mock Game", "PPSA01234", ".exfat");
        assert_eq!(out, Path::new("/nowhere/[Mock Game]-[PPSA01234].exfat"));
        assert_eq!(convert_args("/g/PPSA01234", "exfat", "fast", Some(&out)),
            ["convert", "/g/PPSA01234", "--to", "exfat", "--password-stdin", "-o", "/nowhere/[Mock Game]-[PPSA01234].exfat"]);
        assert_eq!(convert_args("/g/a.zip", "pkg", "fast", None),
            ["convert", "/g/a.zip", "--to", "pkg", "--kraken", "fast", "--password-stdin"]);
    }

    #[test]
    fn retail_and_ps4_packages_are_named_not_opened() {
        let dir = setup();
        let mk = |name: &str, head: &[u8]| {
            let mut b = vec![0u8; 0x100];
            b[..head.len()].copy_from_slice(head);
            if head.starts_with(b"\x7FCNT") { b[0x40..0x40 + 36].copy_from_slice(b"UP0001-CUSA00001_00-ABCDEFGHIJKLMNOP"); }
            let p = dir.join(name);
            std::fs::write(&p, b).unwrap();
            p.display().to_string()
        };
        let retail = mk("retail.pkg", b"\x7FFIH\x01\x80\x03\x00");
        assert!(fpkg_probe(retail, String::new(), String::new(), None).err().unwrap().starts_with("This is a retail PS5 package"));
        let ps4 = mk("ps4.pkg", b"\x7FCNT\x00\x00\x00\x01");
        let e = fpkg_probe(ps4, String::new(), String::new(), None).err().unwrap();
        assert!(e.contains("PS4 package (fake (debug), content id UP0001-CUSA00001_00-ABCDEFGHIJKLMNOP)"), "{e}");
        // A debug FIH goes on to forge (the mock answers).
        let debug = mk("debug.pkg", b"\x7FFIH\x01\x00\x03\x00");
        let r = fpkg_probe(debug, String::new(), String::new(), None).unwrap();
        assert_eq!(r.package_bytes, 0x100);
        assert!(r.file_list.is_empty(), "files only when asked");
        let ds = dir.display().to_string();
        assert_eq!(output_name(&ds, "Mock Game", "PPSA01234", "").file_name().unwrap(), "[Mock Game]-[PPSA01234]");
    }
}
