//! Smaller helpers behind the quality-of-life features: notes, disk usage, share codes, mod profiles, comparing two
//! instances and desktop shortcuts.
use crate::mods::{self, Log};
use crate::safety::{self, dir_size, Kind, Target};
use crate::store::{self, Instance};
use crate::util::{self, Res};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

// ---------------------------------------------------------------- notes

const NOTES_FILE: &str = "orbit-notes.txt";
const NOTES_MAX: usize = 64 * 1024;

/// Notes live in their own file in the instance / server folder (not in the settings store, which is capped at 20 KB, and
/// not in the instance's state file, which is rewritten wholesale by every install).
pub fn notes_get(root: &Path) -> Value {
    json!({"text": std::fs::read_to_string(root.join(NOTES_FILE)).unwrap_or_default(), "max": NOTES_MAX})
}

pub fn notes_set(root: &Path, text: &str) -> Res {
    if text.len() > NOTES_MAX { return Err(format!("Notes can be up to {} KB.", NOTES_MAX / 1024)); }
    let f = root.join(NOTES_FILE);
    if text.trim().is_empty() { let _ = std::fs::remove_file(&f); }
    else {
        let tmp = root.join(format!("{NOTES_FILE}.tmp"));
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &f).map_err(|e| e.to_string())?;
    }
    Ok(notes_get(root))
}

// ---------------------------------------------------------------- disk usage

static DISK: Mutex<Option<(Instant, Value)>> = Mutex::new(None);

fn sizes_of(root: &Path, kind: Kind, worlds: &[String]) -> (Value, Vec<(String, u64)>) {
    let (mut w, mut content, mut logs, mut shots, mut other) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut list: Vec<(String, u64)> = vec![];
    let world_tops: HashSet<String> = worlds.iter().map(|x| x.split('/').next().unwrap_or("").to_string()).collect();
    let Ok(rd) = std::fs::read_dir(root) else { return (json!({}), list) };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let size = dir_size(&e.path());
        match name.as_str() {
            "saves" if kind == Kind::Instance => {
                w += size;
                if let Ok(rd) = std::fs::read_dir(e.path()) { for s in rd.flatten() { if s.path().is_dir() { list.push((s.file_name().to_string_lossy().into_owned(), dir_size(&s.path()))); } } }
            }
            "mods" | "plugins" | "resourcepacks" | "shaderpacks" | "datapacks" => content += size,
            "logs" | "crash-reports" => logs += size,
            "screenshots" => shots += size,
            n if kind == Kind::Server && world_tops.contains(n) => { w += size; list.push((name.clone(), size)); }
            _ => other += size,
        }
    }
    list.sort_by(|a, b| b.1.cmp(&a.1));
    (json!({"worlds": w, "content": content, "logs": logs, "screenshots": shots, "other": other, "total": w + content + logs + shots + other}), list)
}

/// Sizes of every instance and server (with a breakdown), the shared game files, backups and the recycle bin.
/// Walking big folders takes a moment, so the answer is kept for five minutes unless `refresh` is set.
pub fn usage(refresh: bool) -> Res {
    if !refresh {
        if let Some((t, v)) = DISK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() { if t.elapsed().as_secs() < 300 { return Ok(v.clone()); } }
    }
    let mut instances: Vec<Value> = vec![];
    let mut worlds_all: Vec<Value> = vec![];
    let mut live_ids: HashSet<String> = HashSet::new();
    for root in store::instance_folders(&store::inst_dir()) {
        let inst = Instance::open(&root);
        let (id, name) = (inst.id(), inst.state["name"].as_str().unwrap_or("").to_string());
        live_ids.insert(id.clone());
        let t = Target { kind: Kind::Instance, id: id.clone(), root: root.clone() };
        let (mut b, list) = sizes_of(&root, Kind::Instance, &t.worlds());
        let backups = dir_size(&safety::stores_root(Kind::Instance, &id));
        b["id"] = json!(id); b["name"] = json!(name); b["backups"] = json!(backups);
        for (w, s) in list.iter().take(5) { worlds_all.push(json!({"kind": "instance", "id": id, "owner": name, "world": w, "size": s})); }
        b["world_list"] = json!(list.iter().take(8).map(|(n, s)| json!({"name": n, "size": s})).collect::<Vec<_>>());
        instances.push(b);
    }
    let mut servers_v: Vec<Value> = vec![];
    let mut live_servers: HashSet<String> = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(crate::servers::servers_dir()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !e.path().is_dir() { continue; }
            live_servers.insert(name.clone());
            let t = Target { kind: Kind::Server, id: name.clone(), root: e.path() };
            let (mut b, list) = sizes_of(&e.path(), Kind::Server, &t.worlds());
            b["id"] = json!(name); b["name"] = json!(name); b["backups"] = json!(dir_size(&safety::stores_root(Kind::Server, &name)));
            for (w, s) in list.iter().take(5) { worlds_all.push(json!({"kind": "server", "id": name, "owner": name, "world": w, "size": s})); }
            b["world_list"] = json!(list.iter().take(8).map(|(n, s)| json!({"name": n, "size": s})).collect::<Vec<_>>());
            servers_v.push(b);
        }
    }
    worlds_all.sort_by(|a, b| b["size"].as_u64().cmp(&a["size"].as_u64()));
    worlds_all.truncate(8);
    // game files shared by every instance (libraries, assets, Java runtimes)
    let mut shared: Vec<(String, u64)> = std::fs::read_dir(store::meta_dir()).map(|rd| rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), dir_size(&e.path()))).collect()).unwrap_or_default();
    shared.sort_by(|a, b| b.1.cmp(&a.1));
    // backups whose instance / server is gone for good
    let in_trash: HashSet<String> = safety::list_trash()["items"].as_array().into_iter().flatten().filter_map(|i| i["id"].as_str().map(String::from)).collect();
    let mut orphans: Vec<Value> = vec![];
    for (kind, live) in [(Kind::Instance, &live_ids), (Kind::Server, &live_servers)] {
        if let Ok(rd) = std::fs::read_dir(store::data_home().join("backups").join(kind.word())) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().into_owned();
                if live.contains(&id) || in_trash.contains(&id) { continue; }
                orphans.push(json!({"kind": kind.word(), "id": id, "size": dir_size(&e.path())}));
            }
        }
    }
    let trash = safety::list_trash();
    let trash_total: u64 = trash["items"].as_array().into_iter().flatten().filter_map(|i| i["size"].as_u64()).sum();
    let sum = |v: &Vec<Value>| -> u64 { v.iter().filter_map(|x| x["total"].as_u64()).sum() };
    let out = json!({
        "instances": instances, "servers": servers_v, "biggest_worlds": worlds_all,
        "shared": {"total": shared.iter().map(|x| x.1).sum::<u64>(), "parts": shared.iter().take(6).map(|(n, s)| json!({"name": n, "size": s})).collect::<Vec<_>>()},
        "backups_total": dir_size(&store::data_home().join("backups")), "trash_total": trash_total, "orphans": orphans,
        "logs_total": instances.iter().chain(servers_v.iter()).filter_map(|x| x["logs"].as_u64()).sum::<u64>(),
        "total": sum(&instances) + sum(&servers_v),
    });
    *DISK.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), out.clone()));
    Ok(out)
}

fn clear_logs(root: &Path) -> u64 {
    let mut freed = 0;
    for d in ["logs", "crash-reports"] {
        let dir = root.join(d);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let size = dir_size(&p);
            let gone = if p.is_dir() { std::fs::remove_dir_all(&p).is_ok() } else { std::fs::remove_file(&p).is_ok() };
            if gone { freed += size; }
        }
    }
    freed
}

/// Safe clean-ups only: logs and crash reports (never worlds), and backups left behind by deleted instances.
pub fn clean(what: &str, kind: &str, id: &str) -> Res {
    let freed = match what {
        "logs" => {
            let mut targets: Vec<Target> = vec![];
            if id.is_empty() {
                targets.extend(store::instance_folders(&store::inst_dir()).iter().filter_map(|p| Target::instance(&p.file_name().unwrap().to_string_lossy()).ok()));
                if let Ok(rd) = std::fs::read_dir(crate::servers::servers_dir()) {
                    targets.extend(rd.flatten().filter_map(|e| { let n = e.file_name().to_string_lossy().into_owned(); if n.starts_with('.') { None } else { Target::server(&n).ok() } }));
                }
            } else { targets.push(Target::of(if kind == "server" { Kind::Server } else { Kind::Instance }, id)?); }
            targets.iter().filter(|t| !t.running()).map(|t| clear_logs(&t.root)).sum::<u64>()
        }
        "orphans" => {
            let u = usage(true)?;
            let mut n = 0;
            for o in u["orphans"].as_array().into_iter().flatten() {
                let (k, i) = (o["kind"].as_str().unwrap_or(""), o["id"].as_str().unwrap_or(""));
                if !util_plain(i) || !["instances", "servers"].contains(&k) { continue; }
                let p = store::data_home().join("backups").join(k).join(i);
                n += dir_size(&p);
                let _ = std::fs::remove_dir_all(&p);
            }
            n
        }
        "trash" => { let before = usage(true)?["trash_total"].as_u64().unwrap_or(0); safety::empty_trash(); before }
        _ => return Err("Unknown clean-up.".into()),
    };
    *DISK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(json!({"freed": freed}))
}

fn util_plain(s: &str) -> bool { !s.is_empty() && !s.contains(['/', '\\']) && s != ".." && s != "." }

// ---------------------------------------------------------------- share codes
//
// A code is the instance's recipe, not its files: game version, loader, and for every mod its Modrinth project + version
// (or CurseForge mod + file) id. Whoever pastes it gets the same versions, downloaded fresh. Worlds, configs and files that
// aren't on Modrinth / CurseForge don't travel; an exported .mrpack is for that.

const CODE_PREFIX: &str = "ORB1-";
const CODE_PREFIX2: &str = "ORB2-";

/// Content types a share code can carry, in the order their 2-bit index maps to (matches mods::TYPES, minus "modpack").
const PTYPES: [&str; 4] = ["mod", "resourcepack", "datapack", "shader"];

/// The 62 characters Modrinth / CurseForge ids use, so an 8-character id packs into 6 bytes instead of staying 8.
const B62: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

#[derive(Debug, Clone, PartialEq)]
pub struct ShareMod { pub src: char, pub id: String, pub version: String, pub ptype: String, pub explicit: bool, pub disabled: bool }

#[derive(Debug, Clone, PartialEq)]
pub struct Shared { pub name: String, pub mc: String, pub loader: String, pub lv: String, pub mods: Vec<ShareMod> }

fn is_hosted_key(key: &str) -> bool { !["pack:", "tl:", "imp:"].iter().any(|p| key.starts_with(p)) }

/// Builds the recipe of an instance. The second value lists what couldn't be included (files not found on Modrinth / CurseForge).
pub fn share_of(inst: &Instance) -> (Shared, Vec<String>) {
    let mut skipped = vec![];
    let mut mods_v = vec![];
    for (key, m) in inst.mods() {
        let title = m["title"].as_str().or(m["filename"].as_str()).unwrap_or(key).to_string();
        let ver = m["version_id"].as_str().unwrap_or("");
        let ptype = m["type"].as_str().filter(|t| mods::is_type(t) && *t != "modpack").unwrap_or("mod").to_string();
        if !is_hosted_key(key) || ver.is_empty() { skipped.push(title); continue; }
        let (src, id) = match key.strip_prefix("cf:") { Some(n) => ('C', n.to_string()), None => ('M', key.clone()) };
        mods_v.push(ShareMod { src, id, version: ver.to_string(), ptype, explicit: m["explicit"].as_bool().unwrap_or(false), disabled: m["disabled"] == true });
    }
    mods_v.sort_by(|a, b| (a.src, &a.id).cmp(&(b.src, &b.id)));
    skipped.sort();
    let name: String = inst.state["name"].as_str().unwrap_or("Instance").chars().filter(|c| !c.is_control()).take(48).collect();
    (Shared { name, mc: inst.mc(), loader: inst.loader(), lv: inst.state["config"]["loader_version"].as_str().unwrap_or("").to_string(), mods: mods_v }, skipped)
}

/// The current, compact format: a small binary body (zlib + URL-safe base64) instead of text lines, roughly a third
/// shorter for the same instance. Older ORB1- codes are still accepted, so codes keep working after an update.
pub fn encode(sh: &Shared) -> String {
    encode_v2(sh).unwrap_or_else(|| encode_v1(sh))
}

fn put8(b: &mut Vec<u8>, s: &str) -> Option<()> { if s.len() > 255 { return None; } b.push(s.len() as u8); b.extend_from_slice(s.as_bytes()); Some(()) }

/// "u1ocPkN7" -> the number it encodes in base 62. Only ids that fit 48 bits (every Modrinth id does) pack.
fn b62_val(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 8 { return None; }
    let mut v: u64 = 0;
    for &c in b { v = v.checked_mul(62)?.checked_add(B62.iter().position(|&x| x == c)? as u64)?; }
    if v >= (1u64 << 48) { None } else { Some(v) }
}

/// Always 8 characters (leading zeros included), the inverse of b62_val for the ids Modrinth hands out.
fn b62_digits(v: u64) -> String {
    let mut s = [0u8; 8];
    let mut i = 8;
    let mut v = v;
    for _ in 0..8 { i -= 1; s[i] = B62[(v % 62) as usize]; v /= 62; }
    String::from_utf8_lossy(&s).into_owned()
}

fn zlib_pack(b: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = z.write_all(b);
    z.finish().ok()
}

fn encode_v2(sh: &Shared) -> Option<String> {
    use base64::Engine;
    if sh.mods.len() > u16::MAX as usize { return None; }
    let mut b: Vec<u8> = b"orbit-share 2".to_vec();
    put8(&mut b, &sh.name)?; put8(&mut b, &sh.mc)?; put8(&mut b, &sh.loader)?; put8(&mut b, &sh.lv)?;
    b.extend_from_slice(&(sh.mods.len() as u16).to_le_bytes());
    for m in &sh.mods {
        // Modrinth entries only need the version id: the version itself says which project it belongs to, which is
        // both shorter and harder to tamper with than trusting a pasted project id.
        let packed = m.src == 'M' && b62_val(&m.version).is_some();
        let mut fl = (PTYPES.iter().position(|t| *t == m.ptype).unwrap_or(0) as u8) << 2;
        if m.src == 'C' { fl |= 1; }
        if m.explicit { fl |= 1 << 4; }
        if m.disabled { fl |= 1 << 5; }
        if !packed { fl |= 1 << 6; }
        b.push(fl);
        if packed {
            b.extend_from_slice(&b62_val(&m.version)?.to_be_bytes()[2..]);
        } else {
            put8(&mut b, &m.id)?; put8(&mut b, &m.version)?;
        }
    }
    let z = zlib_pack(&b)?;
    Some(format!("{CODE_PREFIX2}{}", chat_safe(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(z))))
}

/// Chat apps turn _underscores_ into italics and eat them, so a code containing '_' can arrive damaged.
/// The two alphabets differ in exactly one character ('_' vs '+'), so swapping is lossless both ways:
/// codes are emitted without '_', and decode puts '_' back before handing the body to the base64 decoder.
fn chat_safe(b64: &str) -> String { b64.replace('_', "+") }

fn encode_v1(sh: &Shared) -> String {
    use base64::Engine;
    let mut t = format!("orbit-share 1\nname={}\nmc={}\nloader={}\nlv={}\n", sh.name, sh.mc, sh.loader, sh.lv);
    for m in &sh.mods {
        let flags = format!("{}{}", if m.explicit { "e" } else { "" }, if m.disabled { "x" } else { "" });
        t.push_str(&format!("{} {} {} {} {}\n", m.src, m.id, m.version, m.ptype, if flags.is_empty() { "-" } else { &flags }));
    }
    let z = zlib_pack(t.as_bytes()).unwrap_or_default();
    format!("{CODE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(z))
}

fn ident(s: &str, max: usize) -> bool { !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')) }

/// Chat apps eat markdown: Discord / WhatsApp / X turn *asterisks*, _underscores_ and ~tildes~ into bold,
/// italic and underline, so a code pasted through one of them loses those characters and no longer decodes.
/// Two defences: new codes are emitted in an alphabet without any of them (the '_' of base64url becomes '+',
/// which no chat app touches - see chat_safe), and whatever survives still gets cleaned here: markdown marks,
/// quote characters and invisible joiners are dropped so they can't sit inside or around a code body.
fn desanitize(s: &str) -> String {
    s.chars().filter(|&c| !matches!(c,
        '*' | '`' | '~' | '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}' | '\u{AB}' | '\u{BB}'
        | '\u{FEFF}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}')).collect()
}

/// Whether c may sit in a code body. Old ORB1- codes are base64url and use '_'; new ORB2- codes never contain
/// '_' (it became '+'), so a '_' next to an ORB2- body is chat formatting and ends the body. Everything else
/// base64 can hold is shared. Anything outside this set is chat text glued to the code.
fn is_code_char(c: char, p2: bool) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || (if p2 { c == '+' } else { c == '_' })
}

fn bad() -> String { "That doesn't look like an Orbit share code (it starts with ORB2-; older codes start with ORB1-).".to_string() }
fn damaged() -> String { "That code is damaged (it may have been cut short when copied). Copy the whole code and try again.".to_string() }

/// Accepts a pasted code with whatever around it: surrounding text, line breaks from chat apps, markdown wrappers,
/// or an orbit://import/ link. Tries each candidate body and returns the first that decodes.
pub fn decode(code: &str) -> Res<Shared> {
    let clean = desanitize(code);
    let seg = clean.rsplit('/').next().unwrap_or("").to_string();                        // also takes a pasted orbit://import/<code> link
    let mut starts: Vec<usize> = vec![];
    for p in [CODE_PREFIX, CODE_PREFIX2] {
        let mut from = 0;
        while let Some(i) = seg[from..].find(p) { starts.push(from + i); from = from + i + 1; }
    }
    if starts.is_empty() { return Err(bad()); }
    starts.sort();
    starts.dedup();
    let mut last = bad();
    for i in starts {
        let rest = &seg[i..];
        let (p2, body) = match rest.strip_prefix(CODE_PREFIX2) { Some(b) => (true, b), None => (false, &rest[CODE_PREFIX.len()..]) };
        // Two readings of what follows the prefix:
        //   1. stop at the first character that can't be in a code (handles "code + trailing words", markdown wrappers);
        //   2. the same, but with chat line breaks / spaces removed first (handles a code split across lines).
        let cut = body.find(|c: char| !is_code_char(c, p2)).unwrap_or(body.len());
        let mut bodies = vec![&body[..cut]];
        let joined: String = body.chars().filter(|c| is_code_char(*c, p2)).collect();
        bodies.push(&joined);
        for b in bodies {
            let b = if p2 { b.replace('+', "_") } else { b.to_string() };                // '+' stands in for '_' in new codes
            let r = if p2 { decode_v2(&b) } else { decode_v1(&b) };
            match r { Ok(sh) => return Ok(sh), Err(e) => last = e }
        }
    }
    Err(last)
}

fn decode_v1(body: &str) -> Res<Shared> {
    use base64::Engine;
    use std::io::Read;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?;
    let mut text = String::new();
    flate2::read::ZlibDecoder::new(&raw[..]).take(1 << 20).read_to_string(&mut text).map_err(|_| damaged())?;
    let mut lines = text.lines();
    if lines.next() != Some("orbit-share 1") { return Err(bad()); }
    let (mut name, mut mc, mut loader, mut lv) = (String::new(), String::new(), String::new(), String::new());
    let mut list = vec![];
    for l in lines {
        if let Some(v) = l.strip_prefix("name=") { name = v.chars().filter(|c| !c.is_control()).take(48).collect(); }
        else if let Some(v) = l.strip_prefix("mc=") { mc = v.to_string(); }
        else if let Some(v) = l.strip_prefix("loader=") { loader = v.to_string(); }
        else if let Some(v) = l.strip_prefix("lv=") { lv = v.to_string(); }
        else if !l.trim().is_empty() {
            let f: Vec<&str> = l.split(' ').collect();
            if f.len() != 5 { continue; }
            let src = match f[0] { "M" => 'M', "C" => 'C', _ => continue };
            let ok = ident(f[1], 24) && ident(f[2], 24) && mods::is_type(f[3]) && f[3] != "modpack" && (src == 'M' || (f[1].bytes().all(|b| b.is_ascii_digit()) && f[2].bytes().all(|b| b.is_ascii_digit())));
            if !ok { continue; }
            list.push(ShareMod { src, id: f[1].into(), version: f[2].into(), ptype: f[3].into(), explicit: f[4].contains('e'), disabled: f[4].contains('x') });
            if list.len() > 4000 { return Err("That code lists too many mods.".into()); }
        }
    }
    finish(name, mc, loader, lv, list)
}

fn rd<'a>(r: &mut &'a [u8], n: usize) -> Res<&'a [u8]> {
    if r.len() < n { return Err(damaged()); }
    let (h, t) = r.split_at(n);
    *r = t;
    Ok(h)
}

fn decode_v2(body: &str) -> Res<Shared> {
    use base64::Engine;
    use std::io::Read;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).map_err(|_| bad())?;
    let mut data = vec![];
    flate2::read::ZlibDecoder::new(&raw[..]).take(4 << 20).read_to_end(&mut data).map_err(|_| damaged())?;
    let mut r = data.as_slice();
    if rd(&mut r, 13)? != &b"orbit-share 2"[..] { return Err(bad()); }
    let mut s8 = |max: usize| -> Res<String> {
        let n = rd(&mut r, 1)?[0] as usize;
        if n > max { return Err(bad()); }
        Ok(String::from_utf8_lossy(rd(&mut r, n)?).into_owned())
    };
    let name = s8(48)?;
    let mc = s8(40)?;
    let loader = s8(24)?;
    let lv = s8(64)?;
    let n = u16::from_le_bytes(rd(&mut r, 2)?.try_into().unwrap()) as usize;
    if n > 4000 { return Err("That code lists too many mods.".into()); }
    let mut list = vec![];
    for _ in 0..n {
        let fl = rd(&mut r, 1)?[0];
        let src = if fl & 1 == 0 { 'M' } else { 'C' };
        let ptype = PTYPES[((fl >> 2) & 3) as usize];
        let (id, version) = if fl & 64 != 0 {
            let id = rd(&mut r, 1)?[0] as usize;
            let id = String::from_utf8_lossy(rd(&mut r, id)?).into_owned();
            let v = rd(&mut r, 1)?[0] as usize;
            let version = String::from_utf8_lossy(rd(&mut r, v)?).into_owned();
            (id, version)
        } else if src == 'M' {
            let mut a = [0u8; 8];
            a[2..].copy_from_slice(rd(&mut r, 6)?);
            (String::new(), b62_digits(u64::from_be_bytes(a)))
        } else { return Err(bad()); };                                                        // CurseForge ids never pack; a packed one is not a code we made
        if src == 'M' { if !ident(&version, 24) || version.bytes().any(|b| !B62.contains(&b)) { continue; } }
        else if !(ident(&id, 24) && id.bytes().all(|b| b.is_ascii_digit()) && ident(&version, 24) && version.bytes().all(|b| b.is_ascii_digit())) { continue; }
        // ^ entries a newer / hostile encoder wrote wrong are skipped, like v1 does
        list.push(ShareMod { src, id, version, ptype: ptype.into(), explicit: fl & 16 != 0, disabled: fl & 32 != 0 });
    }
    if !r.is_empty() { return Err(bad()); }
    finish(name.chars().filter(|c| !c.is_control()).collect(), mc, loader, lv, list)
}

fn finish(name: String, mc: String, loader: String, lv: String, mods: Vec<ShareMod>) -> Res<Shared> {
    let name = if name.trim().is_empty() { "Shared instance".to_string() } else { name };
    if !ident(&mc, 40) || !(mods::is_loader(&loader) || loader == "vanilla") || (!lv.is_empty() && !ident(&lv, 64)) { return Err(bad()); }
    Ok(Shared { name, mc, loader, lv, mods })
}

pub fn share_inspect(code: &str) -> Res {
    let s = decode(code)?;
    Ok(json!({"name": s.name, "mc": s.mc, "loader": s.loader, "loader_version": s.lv, "mods": s.mods.len(),
              "curseforge": s.mods.iter().filter(|m| m.src == 'C').count()}))
}

/// Installs the exact versions a code names into a freshly made instance. Modrinth ones are fetched in a few bulk
/// requests and installed as they are (the code already lists every dependency, so none is resolved again).
pub fn share_apply(inst: &mut Instance, sh: &Shared, log: &mut Log) -> Res<()> {
    util::track_expected(sh.mods.len());
    let mr: Vec<&ShareMod> = sh.mods.iter().filter(|m| m.src == 'M').collect();
    let mut versions: BTreeMap<String, Value> = BTreeMap::new();
    let mut projects: BTreeMap<String, Value> = BTreeMap::new();
    for chunk in mr.chunks(40) {
        let ids: Vec<&str> = chunk.iter().map(|m| m.version.as_str()).collect();
        for v in mods::api_get("/versions", &[("ids", mods::jl(&ids))])?.as_array().into_iter().flatten() { versions.insert(v["id"].as_str().unwrap_or("").to_string(), v.clone()); }
    }
    // v2 codes only carry the version id; the version itself says which project it belongs to, so that's what we trust
    let mut pid_of: BTreeMap<String, String> = BTreeMap::new();
    for v in versions.values() {
        if let Some(pid) = v["project_id"].as_str() { pid_of.insert(v["id"].as_str().unwrap_or("").to_string(), pid.to_string()); }
    }
    let mut pids: Vec<String> = pid_of.values().cloned().collect();
    pids.sort();
    pids.dedup();
    for chunk in pids.chunks(40) {
        let ids: Vec<&str> = chunk.iter().map(|s| s.as_str()).collect();
        for p in mods::api_get("/projects", &[("ids", mods::jl(&ids))])?.as_array().into_iter().flatten() { projects.insert(p["id"].as_str().unwrap_or("").to_string(), p.clone()); }
    }
    let mut disabled: Vec<String> = vec![];
    for m in &mr {
        let Some(v) = versions.get(&m.version) else { log.push(format!("! (version {}) is no longer on Modrinth, skipped", m.version)); continue };
        let Some(pid) = pid_of.get(&m.version) else { log.push(format!("! version {} has no project on Modrinth, skipped", m.version)); continue };
        let Some(meta) = projects.get(pid) else { log.push(format!("! project {} could not be loaded, skipped", pid)); continue };
        let title = meta["title"].as_str().unwrap_or(pid.as_str()).to_string();
        let Some(f) = mods::primary_file(v) else { log.push(format!("! {title}: that version has no files")); continue };
        let dest = inst.dir_for(Some(&m.ptype));
        match util::download_file(f["url"].as_str().unwrap_or(""), &dest, f["filename"].as_str().unwrap_or(""), Some("sha512"), f["hashes"]["sha512"].as_str()) {
            Ok(filename) => {
                let ver = v["version_number"].as_str().unwrap_or("").to_string();
                inst.mods_mut().insert(pid.clone(), json!({"type": m.ptype, "icon_url": meta["icon_url"], "title": title, "slug": meta["slug"],
                    "source": "modrinth", "version_id": v["id"], "version": ver, "filename": filename, "explicit": m.explicit}));
                if m.disabled { disabled.push(pid.clone()); }
                log.push(format!("+ {title} {ver}"));
            }
            Err(e) => log.push(format!("! {title}: {e}")),
        }
    }
    inst.save()?;
    let mut seen = HashSet::new();
    for m in sh.mods.iter().filter(|m| m.src == 'C') {
        let Ok(id) = m.id.parse::<i64>() else { continue };
        if mods::cf_key().is_empty() { log.push(format!("! CurseForge mod {id} needs a CurseForge key (Settings > CurseForge), skipped")); continue; }
        if let Err(e) = mods::install_cf(inst, id, m.explicit, &mut seen, &m.ptype, log) { log.push(format!("! CurseForge mod {id}: {e}")); }
        if m.disabled { disabled.push(format!("cf:{id}")); }
    }
    inst.save()?;
    for k in disabled { if inst.mods().contains_key(&k) { let _ = crate::api::toggle_content(inst, &k); } }
    Ok(())
}

// ---------------------------------------------------------------- mod profiles

const PROFILES_FILE: &str = "orbit-profiles.json";
const MAX_PROFILES: usize = 20;

fn profiles_read(root: &Path) -> Value {
    std::fs::read_to_string(root.join(PROFILES_FILE)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(|v| v["profiles"].is_object()).unwrap_or(json!({"profiles": {}}))
}

fn profiles_write(root: &Path, v: &Value) -> Res<()> { std::fs::write(root.join(PROFILES_FILE), v.to_string()).map_err(|e| e.to_string()) }

fn profile_name(n: &str) -> Res<String> {
    let n: String = n.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    if n.is_empty() { Err("Give the profile a name.".into()) } else { Ok(n) }
}

fn keys_of(v: &Value) -> Vec<String> { v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect() }

/// A profile is the set of enabled and disabled content at the moment it was saved. Content installed later isn't in it
/// and is left as it is when the profile is applied.
pub fn profiles_get(inst: &Instance) -> Value {
    let data = profiles_read(&inst.root);
    let now: BTreeMap<&String, bool> = inst.mods().iter().map(|(k, m)| (k, m["disabled"] != true)).collect();
    let mut list: Vec<Value> = vec![];
    let mut current = Value::Null;
    for (name, p) in data["profiles"].as_object().into_iter().flatten() {
        let (on, off) = (keys_of(&p["enabled"]), keys_of(&p["disabled"]));
        let same = on.iter().all(|k| now.get(k).map(|e| *e).unwrap_or(true)) && off.iter().all(|k| now.get(k).map(|e| !*e).unwrap_or(true));
        if same && current.is_null() { current = json!(name); }
        list.push(json!({"name": name, "enabled": on.len(), "disabled": off.len(), "saved": p["saved"], "current": same}));
    }
    json!({"profiles": list, "current": current, "enabled": now.values().filter(|e| **e).count(), "disabled": now.values().filter(|e| !**e).count()})
}

pub fn profile_save(inst: &Instance, name: &str) -> Res<()> {
    let name = profile_name(name)?;
    let mut data = profiles_read(&inst.root);
    if data["profiles"].as_object().map(|o| o.len()).unwrap_or(0) >= MAX_PROFILES && data["profiles"].get(&name).is_none() { return Err(format!("You can keep up to {MAX_PROFILES} profiles.")); }
    let on: Vec<&String> = inst.mods().iter().filter(|(_, m)| m["disabled"] != true).map(|(k, _)| k).collect();
    let off: Vec<&String> = inst.mods().iter().filter(|(_, m)| m["disabled"] == true).map(|(k, _)| k).collect();
    data["profiles"][name.as_str()] = json!({"enabled": on, "disabled": off, "saved": store::now() as u64});
    profiles_write(&inst.root, &data)
}

pub fn profile_delete(inst: &Instance, name: &str) -> Res<()> {
    let mut data = profiles_read(&inst.root);
    if data["profiles"].as_object_mut().and_then(|o| o.remove(name)).is_none() { return Err("That profile doesn't exist.".into()); }
    profiles_write(&inst.root, &data)
}

/// Turns on and off what the profile says. Returns how many items changed.
pub fn profile_apply(inst: &mut Instance, name: &str) -> Res<usize> {
    let data = profiles_read(&inst.root);
    let p = data["profiles"].get(name).filter(|p| p.is_object()).ok_or("That profile doesn't exist.")?;
    let (on, off) = (keys_of(&p["enabled"]), keys_of(&p["disabled"]));
    let mut n = 0;
    for (keys, want_enabled) in [(&on, true), (&off, false)] {
        for k in keys {
            let Some(m) = inst.mods().get(k) else { continue };
            if (m["disabled"] != true) != want_enabled { crate::api::toggle_content(inst, k)?; n += 1; }
        }
    }
    Ok(n)
}

// ---------------------------------------------------------------- compare two instances

/// What identifies "the same mod" in two instances: its project slug when it came from Modrinth / CurseForge, otherwise the
/// file name without its version tail ("create-1.20.1-0.5.1.jar" -> "create").
fn same_mod_id(key: &str, m: &Value) -> String {
    if is_hosted_key(key) {
        if let Some(s) = m["slug"].as_str().filter(|s| !s.is_empty()) { return s.to_lowercase(); }
        return key.to_lowercase();
    }
    let f = m["filename"].as_str().unwrap_or(key).to_lowercase();
    let f = f.trim_end_matches(".disabled").trim_end_matches(".jar").trim_end_matches(".zip").to_string();
    let bytes = f.as_bytes();
    for i in 1..bytes.len().saturating_sub(1) {
        if matches!(bytes[i], b'-' | b'_' | b'+' | b' ') && (bytes[i + 1].is_ascii_digit() || (bytes[i + 1] == b'v' && bytes.get(i + 2).map(|c| c.is_ascii_digit()).unwrap_or(false))) { return f[..i].to_string(); }
    }
    f
}

fn compare_map(inst: &Instance) -> BTreeMap<String, Value> {
    inst.mods().iter().map(|(k, m)| (format!("{}:{}", m["type"].as_str().unwrap_or("mod"), same_mod_id(k, m)),
        json!({"title": m["title"].as_str().or(m["filename"].as_str()).unwrap_or(k), "type": m["type"].as_str().unwrap_or("mod"),
               "version": m["version"].as_str().filter(|v| !v.is_empty()).or(m["filename"].as_str()).unwrap_or(""), "disabled": m["disabled"] == true}))).collect()
}

pub fn compare(a: &Instance, b: &Instance) -> Value {
    let (ma, mb) = (compare_map(a), compare_map(b));
    let (mut only_a, mut only_b, mut changed, mut toggled) = (vec![], vec![], vec![], vec![]);
    let mut same = 0;
    for (k, x) in &ma {
        match mb.get(k) {
            None => only_a.push(x.clone()),
            Some(y) if x["version"] != y["version"] => changed.push(json!({"title": x["title"], "type": x["type"], "a": x["version"], "b": y["version"], "a_disabled": x["disabled"], "b_disabled": y["disabled"]})),
            Some(y) if x["disabled"] != y["disabled"] => toggled.push(json!({"title": x["title"], "type": x["type"], "version": x["version"], "a_disabled": x["disabled"], "b_disabled": y["disabled"]})),
            Some(_) => same += 1,
        }
    }
    for (k, y) in &mb { if !ma.contains_key(k) { only_b.push(y.clone()); } }
    let head = |i: &Instance| json!({"id": i.id(), "name": i.state["name"], "mc": i.mc(), "loader": i.loader(), "loader_version": i.state["config"]["loader_version"].as_str().unwrap_or(""), "count": i.mods().len()});
    let by_title = |v: &mut Vec<Value>| v.sort_by(|p, q| p["title"].as_str().unwrap_or("").to_lowercase().cmp(&q["title"].as_str().unwrap_or("").to_lowercase()));
    for v in [&mut only_a, &mut only_b, &mut changed, &mut toggled] { by_title(v); }
    json!({"a": head(a), "b": head(b), "only_a": only_a, "only_b": only_b, "changed": changed, "toggled": toggled, "same": same,
           "same_setup": a.mc() == b.mc() && a.loader() == b.loader() && a.state["config"]["loader_version"] == b.state["config"]["loader_version"]})
}

// ---------------------------------------------------------------- shortcuts

fn file_safe(n: &str) -> String {
    let s: String = n.chars().map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { ' ' } else { c }).collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = s.trim_matches('.').to_string();
    if s.is_empty() { "Orbit instance".into() } else { s.chars().take(60).collect() }
}

/// A PNG wrapped as a one-image .ico (Windows Vista and later read PNG inside an icon), or None if it isn't a PNG of 256 px or less.
pub fn ico_from_png(png: &[u8]) -> Option<Vec<u8>> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" { return None; }
    let (w, h) = (u32::from_be_bytes(png[16..20].try_into().ok()?), u32::from_be_bytes(png[20..24].try_into().ok()?));
    if w == 0 || h == 0 || w > 256 || h > 256 { return None; }
    let mut o = vec![0, 0, 1, 0, 1, 0, if w == 256 { 0 } else { w as u8 }, if h == 256 { 0 } else { h as u8 }, 0, 0, 1, 0, 32, 0];
    o.extend((png.len() as u32).to_le_bytes());
    o.extend(22u32.to_le_bytes());
    o.extend_from_slice(png);
    Some(o)
}

fn desktop_exec_quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() { if matches!(c, '"' | '`' | '$' | '\\') { o.push('\\'); } o.push(c); }
    o.push('"');
    o
}

/// Creates a shortcut that opens Orbit and starts this instance (`orbit --launch <id>`). `place` = "desktop" or "menu"
/// (the Start menu on Windows, the application menu on Linux). Returns where it was written.
pub fn create_shortcut(inst: &Instance, place: &str) -> Res {
    let id = inst.id();
    let name = inst.state["name"].as_str().unwrap_or(&id).to_string();
    let title = file_safe(&name);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let icon_src = inst.state["icon"].as_str().filter(|f| !f.is_empty()).map(|f| inst.root.join(f)).filter(|p| p.is_file());
    let png = icon_src.as_ref().and_then(|p| std::fs::read(p).ok()).filter(|b| b.starts_with(b"\x89PNG"));
    let assets = store::data_home().join("shortcuts");
    if cfg!(windows) {
        let mut icon = exe.to_string_lossy().into_owned();
        if let Some(ico) = png.as_deref().and_then(ico_from_png) {
            let _ = std::fs::create_dir_all(&assets);
            let f = assets.join(format!("{id}.ico"));
            if std::fs::write(&f, ico).is_ok() { icon = f.to_string_lossy().into_owned(); }
        }
        let script = "$ErrorActionPreference='Stop'\n\
            if ($env:ORB_WHERE -eq 'menu') { $d = Join-Path ([Environment]::GetFolderPath('Programs')) 'Orbit' } else { $d = [Environment]::GetFolderPath('Desktop') }\n\
            New-Item -ItemType Directory -Force -Path $d | Out-Null\n\
            $p = Join-Path $d ($env:ORB_NAME + '.lnk')\n\
            $s = (New-Object -ComObject WScript.Shell).CreateShortcut($p)\n\
            $s.TargetPath = $env:ORB_EXE\n\
            $s.Arguments = '--launch ' + $env:ORB_ID\n\
            $s.WorkingDirectory = Split-Path $env:ORB_EXE\n\
            $s.Description = 'Launch ' + $env:ORB_TITLE + ' with Orbit'\n\
            $s.IconLocation = $env:ORB_ICON\n\
            $s.Save()\n\
            Write-Output $p";
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
            .env("ORB_WHERE", if place == "menu" { "menu" } else { "desktop" }).env("ORB_NAME", &title).env("ORB_EXE", &exe).env("ORB_ID", &id).env("ORB_TITLE", &name).env("ORB_ICON", &icon)
            .stdin(std::process::Stdio::null());
        #[cfg(windows)] { use std::os::windows::process::CommandExt; c.creation_flags(0x08000000); }
        let out = c.output().map_err(|e| format!("Couldn't create the shortcut: {e}"))?;
        if !out.status.success() { return Err(format!("Couldn't create the shortcut: {}", String::from_utf8_lossy(&out.stderr).trim())); }
        return Ok(json!({"path": String::from_utf8_lossy(&out.stdout).trim()}));
    }
    if cfg!(target_os = "macos") { return Err("Shortcuts aren't available on macOS yet.".into()); }
    // Linux: a .desktop file
    let home = store::home_dir();
    let dir = if place == "menu" { home.join(".local/share/applications") } else { linux_desktop_dir() };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let icon = match png { Some(b) => { let _ = std::fs::create_dir_all(&assets); let f = assets.join(format!("{id}.png")); std::fs::write(&f, b).ok().map(|_| f.to_string_lossy().into_owned()).unwrap_or_else(|| "orbit".into()) } None => "orbit".into() };
    let file = dir.join(if place == "menu" { format!("orbit-{id}.desktop") } else { format!("{title}.desktop") });
    let body = format!("[Desktop Entry]\nType=Application\nName={}\nComment=Launch {} with Orbit\nExec={} --launch {id}\nIcon={icon}\nCategories=Game;\nTerminal=false\n",
        title, title, desktop_exec_quote(&exe.to_string_lossy()));
    std::fs::write(&file, body).map_err(|e| e.to_string())?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)); }
    let _ = std::process::Command::new("gio").args(["set"]).arg(&file).arg("metadata::trusted").arg("true").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    if place == "menu" { let _ = std::process::Command::new("update-desktop-database").arg(&dir).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status(); }
    Ok(json!({"path": file.to_string_lossy()}))
}

fn linux_desktop_dir() -> PathBuf {
    if let Ok(o) = std::process::Command::new("xdg-user-dir").arg("DESKTOP").stdin(std::process::Stdio::null()).output() {
        let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !p.is_empty() && Path::new(&p).is_dir() { return PathBuf::from(p); }
    }
    store::home_dir().join("Desktop")
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_instance(root: &Path) -> Instance {
        std::fs::create_dir_all(root.join("mods")).unwrap();
        let mut i = Instance::open(root);
        i.state = json!({"name": "Pack A", "config": {"mc": "1.20.1", "loader": "fabric", "loader_version": "0.15.7"}, "mods": {
            "AANobbMI": {"type": "mod", "title": "Sodium", "slug": "sodium", "source": "modrinth", "version_id": "u1ocPkN7", "version": "0.5.8", "filename": "sodium-0.5.8.jar", "explicit": true},
            "P7dR8mSH": {"type": "mod", "title": "Fabric API", "slug": "fabric-api", "source": "modrinth", "version_id": "Ab12Cd34", "version": "0.92.0", "filename": "fabric-api-0.92.0.jar", "explicit": false, "disabled": true},
            "cf:306612": {"type": "mod", "title": "Some CF mod", "slug": "cfmod", "source": "curseforge", "version_id": "4711", "version": "1.0", "filename": "cfmod.jar", "explicit": true},
            "imp:mods/handmade-1.2": {"type": "mod", "title": "Handmade", "slug": "handmade-1.2", "source": "imported", "filename": "handmade-1.2.jar", "version_id": ""},
        }});
        std::fs::write(root.join("mods/sodium-0.5.8.jar"), b"a").unwrap();
        std::fs::write(root.join("mods/fabric-api-0.92.0.jar.disabled"), b"b").unwrap();
        i
    }

    #[test]
    fn share_code_round_trip() {
        let tmp = std::env::temp_dir().join(format!("orbit-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let inst = demo_instance(&tmp);
        let (sh, skipped) = share_of(&inst);
        assert_eq!(skipped, vec!["Handmade"], "files that aren't on Modrinth / CurseForge can't travel in a code");
        assert_eq!(sh.mods.len(), 3);
        let code = encode(&sh);
        assert!(code.starts_with("ORB2-") && !code.contains(char::is_whitespace));
        assert!(!code.contains('_'), "no underscores: chat apps eat them (Discord italics)");
        let back = decode(&code).unwrap();
        // v2 codes carry only version ids for Modrinth mods; the project comes back from the version itself on import
        assert_eq!((back.name.as_str(), back.mc.as_str(), back.loader.as_str(), back.lv.as_str()), (sh.name.as_str(), sh.mc.as_str(), sh.loader.as_str(), sh.lv.as_str()));
        assert_eq!(back.mods.len(), 3);
        assert!(back.mods.iter().any(|m| m.src == 'M' && m.id.is_empty() && m.version == "u1ocPkN7" && m.explicit && !m.disabled));
        assert!(back.mods.iter().any(|m| m.src == 'M' && m.id.is_empty() && m.version == "Ab12Cd34" && m.disabled && !m.explicit));
        assert!(back.mods.iter().any(|m| m.src == 'C' && m.id == "306612" && m.version == "4711"));
        assert_eq!(decode(&format!("orbit://import/{code}\n")).unwrap().mods.len(), 3, "a pasted link works too");
        assert_eq!(decode(&format!("Sure! Here you go:\n\n{code}\n\nenjoy :)\n")).unwrap().mods.len(), 3, "a code pasted out of a chat works too");
        // chat-app damage: markdown wrappers stripped by the app, or left in the raw text; and the old-format '_' swapped for '+'
        assert_eq!(decode(&format!("**{code}**")).unwrap().mods.len(), 3, "bold-wrapped code works");
        assert_eq!(decode(&format!("_{code}_")).unwrap().mods.len(), 3, "italic-wrapped code works");
        assert_eq!(decode(&format!("~{code}~ check it out")).unwrap().mods.len(), 3, "strike-wrapped code works");
        assert_eq!(decode(&format!("here: {code}\u{200b} thanks!")).unwrap().mods.len(), 3, "invisible joiners ignored");
        let old_code = encode_v1(&sh);
        assert_eq!(decode(&format!("*{old_code}* enjoy")).unwrap(), sh, "an old code wrapped in markdown still works");
        // older ORB1- codes still decode, and keep the project id they carry
        let old = encode_v1(&sh);
        assert!(old.starts_with("ORB1-"));
        assert_eq!(decode(&old).unwrap(), sh);
        assert!(code.len() < old.len(), "the new format should be the shorter of the two");
        let i = share_inspect(&code).unwrap();
        assert_eq!((i["mods"].as_i64(), i["curseforge"].as_i64(), i["name"].as_str()), (Some(3), Some(1), Some("Pack A")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn share_code_rejects_junk_and_stays_small() {
        for bad in ["", "hello", "ORB1-", "ORB1-!!!!", "ORB1-AAAA", "ORB2-AAAA", "ORB2-"] { assert!(decode(bad).is_err(), "{bad:?}"); }
        // a pack of 150 mods stays a few KB at most
        let sh = Shared { name: "Big".into(), mc: "1.21.1".into(), loader: "neoforge".into(), lv: "21.1.77".into(),
            mods: (0u32..150).map(|i| ShareMod { src: 'M', id: format!("{:08x}", i.wrapping_mul(2654435761u32)), version: format!("{:08x}", i.wrapping_mul(40503u32)), ptype: "mod".into(), explicit: i % 3 == 0, disabled: false }).collect() };
        let code = encode(&sh);
        assert!(code.len() < 3000, "{}", code.len());
        assert_eq!(decode(&code).unwrap().mods.len(), 150);
        // hostile content inside a valid envelope is dropped, not trusted
        use base64::Engine; use std::io::Write;
        let evil = "orbit-share 1\nname=x\nmc=1.20.1\nloader=fabric\nlv=\nM ../../etc evil mod e\nM AANobbMI u1ocPkN7 mod e\nM AANobbMI u1ocPkN7 nothing e\n";
        let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast()); z.write_all(evil.as_bytes()).unwrap();
        let code = format!("ORB1-{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(z.finish().unwrap()));
        assert_eq!(decode(&code).unwrap().mods.len(), 1);
        let evil2 = evil.replace("loader=fabric", "loader=../x");
        let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast()); z.write_all(evil2.as_bytes()).unwrap();
        assert!(decode(&format!("ORB1-{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(z.finish().unwrap()))).is_err());
    }

    #[test]
    fn profiles_save_apply_and_detect_current() {
        let tmp = std::env::temp_dir().join(format!("orbit-prof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut inst = demo_instance(&tmp);
        inst.state["mods"]["cf:306612"]["disabled"] = json!(true);                 // keep the test about files that exist
        inst.state["mods"].as_object_mut().unwrap().remove("cf:306612");
        inst.save().unwrap();
        profile_save(&inst, "Everything").unwrap();                                // Sodium on, Fabric API off
        assert_eq!(profiles_get(&inst)["current"], "Everything");
        // enable Fabric API, disable Sodium and save that as "Other"
        crate::api::toggle_content(&mut inst, "P7dR8mSH").unwrap();
        crate::api::toggle_content(&mut inst, "AANobbMI").unwrap();
        assert!(tmp.join("mods/fabric-api-0.92.0.jar").is_file() && tmp.join("mods/sodium-0.5.8.jar.disabled").is_file());
        assert!(profiles_get(&inst)["current"].is_null(), "nothing matches right now");
        profile_save(&inst, "Other").unwrap();
        // a mod installed later is not touched by switching
        inst.state["mods"]["newmod01"] = json!({"type": "mod", "title": "New", "filename": "new.jar", "source": "modrinth", "version_id": "x"});
        std::fs::write(tmp.join("mods/new.jar"), b"n").unwrap();
        inst.save().unwrap();
        assert_eq!(profile_apply(&mut inst, "Everything").unwrap(), 2);
        assert!(tmp.join("mods/sodium-0.5.8.jar").is_file() && tmp.join("mods/fabric-api-0.92.0.jar.disabled").is_file() && tmp.join("mods/new.jar").is_file());
        let g = profiles_get(&inst);
        assert_eq!(g["current"], "Everything");
        assert_eq!(profile_apply(&mut inst, "Everything").unwrap(), 0, "applying the current state changes nothing");
        profile_delete(&inst, "Other").unwrap();
        assert!(profile_delete(&inst, "Other").is_err() && profile_apply(&mut inst, "Other").is_err());
        assert!(profile_save(&inst, "   ").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compare_finds_differences() {
        let (ta, tb) = (std::env::temp_dir().join(format!("orbit-cmpa-{}", std::process::id())), std::env::temp_dir().join(format!("orbit-cmpb-{}", std::process::id())));
        let a = demo_instance(&ta);
        let mut b = demo_instance(&tb);
        b.state["name"] = json!("Pack B");
        b.state["mods"]["AANobbMI"]["version"] = json!("0.5.9");
        b.state["mods"]["P7dR8mSH"]["disabled"] = json!(false);
        b.state["mods"]["imp:mods/handmade-1.2"]["filename"] = json!("handmade-1.3.jar");
        b.state["mods"]["newmod01"] = json!({"type": "mod", "title": "Only in B", "slug": "onlyb", "version": "2", "filename": "b.jar", "source": "modrinth", "version_id": "x"});
        b.state["mods"].as_object_mut().unwrap().remove("cf:306612");
        let c = compare(&a, &b);
        assert_eq!(c["only_a"][0]["title"], "Some CF mod");
        assert_eq!(c["only_b"][0]["title"], "Only in B");
        let ch: Vec<&str> = c["changed"].as_array().unwrap().iter().filter_map(|x| x["title"].as_str()).collect();
        assert!(ch.contains(&"Sodium") && ch.contains(&"Handmade"), "{ch:?}");
        assert_eq!(c["toggled"][0]["title"], "Fabric API");
        assert_eq!(c["same_setup"], true);
        assert_eq!(same_mod_id("imp:x", &json!({"filename": "create-1.20.1-0.5.1.f.jar"})), "create");
        assert_eq!(same_mod_id("imp:x", &json!({"filename": "sodium-fabric-0.5.8+mc1.20.1.jar.disabled"})), "sodium-fabric");
        assert_eq!(same_mod_id("imp:x", &json!({"filename": "iris.jar"})), "iris");
        let _ = (std::fs::remove_dir_all(&ta), std::fs::remove_dir_all(&tb));
    }

    #[test]
    fn notes_and_icons() {
        let tmp = std::env::temp_dir().join(format!("orbit-notes-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(notes_get(&tmp)["text"], "");
        assert_eq!(notes_set(&tmp, "needs 6 GB\nno Create updates").unwrap()["text"], "needs 6 GB\nno Create updates");
        assert!(notes_set(&tmp, &"x".repeat(NOTES_MAX + 1)).is_err());
        notes_set(&tmp, "  ").unwrap();
        assert!(!tmp.join(NOTES_FILE).exists());
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(256u32.to_be_bytes()); png.extend(256u32.to_be_bytes()); png.extend([8, 6, 0, 0, 0]);
        let ico = ico_from_png(&png).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 22);
        assert_eq!(&ico[22..], &png[..]);
        png[16..20].copy_from_slice(&512u32.to_be_bytes());
        assert!(ico_from_png(&png).is_none() && ico_from_png(b"nope").is_none());
        assert_eq!(file_safe("My: pack/v2?"), "My pack v2");
        assert_eq!(desktop_exec_quote("/a b/$x"), "\"/a b/\\$x\"");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
