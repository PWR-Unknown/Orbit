//! The skin library: the player's saved skins (PNG files plus a small index) and which one is active.
//!
//! A skin comes from an uploaded file, a direct https link to a PNG, or a Minecraft username. Whatever the source, the
//! PNG is validated (a real PNG of 64x64 or 64x32) and kept locally, so the library works offline and nothing has to
//! be fetched again. A skin may also carry a public https `link`; SkinsRestorer's `/skin url` needs one, and a file
//! that was uploaded from the device only has one if the player attaches it.
use crate::store;
use crate::util::Res;
use base64::Engine;
use serde_json::{json, Value};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

static LOCK: Mutex<()> = Mutex::new(());
/// The Orbit Skin mod jars bundled into Orbit: (loader, Minecraft version, jar). Orbit installs the matching one into an
/// instance when skin support is switched on; see `sync_mod`. To support another loader or version: build its jar, put it in `assets/`,
/// and add a line here.
static MOD_JARS: &[(&str, &str, &[u8])] = &[
    ("fabric", "26.3", include_bytes!("../assets/orbit-skin.jar")),
    ("neoforge", "26.3", include_bytes!("../assets/orbit-skin-neoforge.jar")),
];
const MAX_PNG: usize = 256 * 1024;
const MAX_SKINS: usize = 200;
const PNG_MAGIC: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn dir() -> PathBuf { store::data_home().join("skins") }
fn lib_path() -> PathBuf { dir().join("library.json") }

fn load() -> Value {
    std::fs::read_to_string(lib_path()).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v["skins"].is_array())
        .unwrap_or_else(|| json!({"skins": [], "active": ""}))
}

fn save(v: &Value) -> Res<()> {
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let tmp = dir().join("library.json.tmp");
    std::fs::write(&tmp, v.to_string()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, lib_path()).map_err(|e| e.to_string())
}

fn lock() -> std::sync::MutexGuard<'static, ()> { LOCK.lock().unwrap_or_else(|e| e.into_inner()) }

fn clean_id(id: &str) -> Res<&str> {
    if id.is_empty() || id.len() > 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) { return Err("That skin doesn't exist.".into()); }
    Ok(id)
}

fn clean_name(n: &str) -> String {
    let s: String = n.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(32).collect();
    if s.is_empty() { "Skin".into() } else { s }
}

fn clean_model(m: &str) -> &'static str { if m == "slim" { "slim" } else { "classic" } }

/// `Ok((width, height))` for a PNG whose header says 64x64 or 64x32 (the only sizes the game accepts for a skin).
pub fn check_png(d: &[u8]) -> Res<(u32, u32)> {
    if d.len() > MAX_PNG { return Err("That file is too large for a skin (the limit is 256 KB).".into()); }
    if d.len() < 33 || &d[..8] != &PNG_MAGIC[..] || &d[12..16] != b"IHDR" { return Err("That isn't a PNG image.".into()); }
    let w = u32::from_be_bytes([d[16], d[17], d[18], d[19]]);
    let h = u32::from_be_bytes([d[20], d[21], d[22], d[23]]);
    if (w, h) != (64, 64) && (w, h) != (64, 32) { return Err(format!("A skin must be 64x64 or 64x32 pixels; this image is {w}x{h}.")); }
    Ok((w, h))
}

// ---------------------------------------------------------------- safe downloads

fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            a.is_loopback() || a.is_private() || a.is_link_local() || a.is_unspecified() || a.is_broadcast()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            a.is_loopback() || a.is_unspecified() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
                || a.to_ipv4_mapped().map_or(false, |v| private_ip(IpAddr::V4(v)))
        }
    }
}

/// The host of an `https://` address, or an error. No userinfo, no port, no other scheme.
fn https_host(url: &str) -> Res<String> {
    let rest = url.strip_prefix("https://").ok_or("Use a link that starts with https://")?;
    let host = rest.split(|c| c == '/' || c == '?' || c == '#').next().unwrap_or("");
    if host.is_empty() || host.contains('@') || host.contains(':') || host.contains(' ') { return Err("That link isn't valid.".into()); }
    Ok(host.to_lowercase())
}

/// Orbit only ever fetches public addresses: a skin link must not be a way to reach the player's own network.
fn host_ok(host: &str) -> Res<()> {
    use std::net::ToSocketAddrs;
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return Err("That address isn't allowed.".into());
    }
    let addrs: Vec<_> = (host, 443u16).to_socket_addrs().map_err(|_| "Couldn't find that address.".to_string())?.collect();
    if addrs.is_empty() || addrs.iter().any(|a| private_ip(a.ip())) { return Err("That address isn't allowed.".into()); }
    Ok(())
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(15)).user_agent("Orbit-Launcher").build()
}

fn read_limited(r: ureq::Response) -> Res<Vec<u8>> {
    let mut buf = Vec::new();
    r.into_reader().take(MAX_PNG as u64 + 1).read_to_end(&mut buf).map_err(|e| format!("Download failed: {e}"))?;
    if buf.len() > MAX_PNG { return Err("That file is too large for a skin (the limit is 256 KB).".into()); }
    Ok(buf)
}

/// GET with https only, public hosts only and at most 3 redirects, each re-checked.
fn download(url: &str) -> Res<Vec<u8>> {
    let a = agent();
    let mut cur = url.trim().to_string();
    for _ in 0..4 {
        let host = https_host(&cur)?;
        host_ok(&host)?;
        let redirect = |loc: Option<&str>| -> Res<String> {
            let loc = loc.ok_or("The link redirected without saying where.")?;
            if loc.starts_with("https://") { Ok(loc.to_string()) }
            else if loc.starts_with('/') { Ok(format!("https://{host}{loc}")) }
            else { Err("The link redirected somewhere that isn't allowed.".into()) }
        };
        match a.get(&cur).call() {
            Ok(r) if (300..400).contains(&r.status()) => { cur = redirect(r.header("location"))?; }
            Ok(r) => return read_limited(r),
            Err(ureq::Error::Status(c, r)) if (300..400).contains(&c) => { cur = redirect(r.header("location"))?; }
            Err(ureq::Error::Status(c, _)) => return Err(format!("The server answered {c}.")),
            Err(e) => return Err(format!("Couldn't download that: {e}")),
        }
    }
    Err("That link redirected too many times.".into())
}

fn get_json(url: &str) -> Res<Option<Value>> {
    match agent().get(url).call() {
        Ok(r) if r.status() == 204 => Ok(None),
        Ok(r) => r.into_json::<Value>().map(Some).map_err(|e| format!("Unexpected answer from Mojang: {e}")),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(ureq::Error::Status(429, _)) => Err("Mojang is limiting lookups right now; try again in a minute.".into()),
        Err(ureq::Error::Status(c, _)) => Err(format!("Mojang answered {c}.")),
        Err(e) => Err(format!("Couldn't reach Mojang: {e}")),
    }
}

/// A Minecraft username -> (skin PNG, "classic" | "slim").
fn mojang_skin(name: &str) -> Res<(Vec<u8>, &'static str)> {
    let name = name.trim();
    if name.is_empty() || name.len() > 16 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("A Minecraft username is 1 to 16 letters, numbers or underscores.".into());
    }
    let prof = get_json(&format!("https://api.mojang.com/users/profiles/minecraft/{name}"))?
        .ok_or("No Minecraft account has that name.")?;
    let id = prof["id"].as_str().filter(|s| s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())).ok_or("Mojang's answer wasn't understood.")?;
    let full = get_json(&format!("https://sessionserver.mojang.com/session/minecraft/profile/{id}"))?
        .ok_or("That account has no profile.")?;
    let val = full["properties"].as_array().into_iter().flatten()
        .find(|p| p["name"] == "textures").and_then(|p| p["value"].as_str())
        .ok_or("That account has no skin.")?;
    let dec = base64::engine::general_purpose::STANDARD.decode(val).map_err(|_| "Mojang's answer wasn't understood.".to_string())?;
    let tex: Value = serde_json::from_slice(&dec).map_err(|_| "Mojang's answer wasn't understood.".to_string())?;
    let skin = &tex["textures"]["SKIN"];
    let url = skin["url"].as_str().ok_or("That account uses a default skin.")?;
    let url = url.replacen("http://", "https://", 1);
    if !url.starts_with("https://textures.minecraft.net/") { return Err("Mojang's answer wasn't understood.".into()); }
    let model = if skin["metadata"]["model"] == "slim" { "slim" } else { "classic" };
    Ok((download(&url)?, model))
}

// ---------------------------------------------------------------- library

/// What the player pastes into chat. SkinsRestorer's `/skin url` needs a public https link, so a skin that only exists
/// as a file has no command until the player attaches one. Keep the syntax in this one place.
fn command_for(s: &Value) -> Value {
    let model = if s["model"] == "slim" { "slim" } else { "classic" };
    if let Some(l) = s["link"].as_str().filter(|l| !l.is_empty()) {
        return json!(format!("/skin url \"{l}\" {model}"));   // the shape SkinsRestorer's upload page generates
    }
    match (s["source"].as_str(), s["from"].as_str()) {
        (Some("name"), Some(n)) if !n.is_empty() => json!(format!("/skin set {n}")),
        _ => Value::Null,
    }
}

/// The same skin as a command for the other mod, "Skin Restorer" by Lionarius. It is a different project from
/// SkinsRestorer with different commands: `/skin set web (classic|slim) "<url>"` and `/skin set mojang <name>`. It needs
/// a real image link, so a `skinsrestorer-axolotl://` value gets no command here.
fn command_for_mod(s: &Value) -> Value {
    let model = if s["model"] == "slim" { "slim" } else { "classic" };
    if let Some(l) = s["link"].as_str().filter(|l| l.starts_with("https://")) {
        return json!(format!("/skin set web {model} \"{l}\""));
    }
    match (s["source"].as_str(), s["from"].as_str()) {
        (Some("name"), Some(n)) if !n.is_empty() => json!(format!("/skin set mojang {n}")),
        _ => Value::Null,
    }
}

pub fn list() -> Res {
    let _g = lock();
    let mut v = load();
    let skins: Vec<Value> = v["skins"].as_array().into_iter().flatten().map(|s| {
        let mut o = s.clone();
        o["command"] = command_for(s);
        o["command_mod"] = command_for_mod(s);
        o
    }).collect();
    v["skins"] = Value::Array(skins);
    Ok(v)
}

fn add_png(name: &str, model: &str, source: &str, from: &str, link: &str, png: &[u8]) -> Res {
    check_png(png)?;
    let g = lock();
    let mut v = load();
    let n = v["skins"].as_array().map_or(0, |a| a.len());
    if n >= MAX_SKINS { return Err(format!("You can keep up to {MAX_SKINS} skins.")); }
    let id = format!("{:016x}", rand::random::<u64>());
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    std::fs::write(dir().join(format!("{id}.png")), png).map_err(|e| e.to_string())?;
    let entry = json!({"id": id, "name": clean_name(name), "model": clean_model(model), "source": source, "from": from, "link": link, "added": store::now()});
    v["skins"].as_array_mut().ok_or("The skin library is damaged.")?.push(entry);
    v["active"] = json!(id);   // a skin you just added is the one in use
    save(&v)?;
    drop(g);
    list()
}

/// `source` is "url" (a direct https link to a PNG) or "name" (a Minecraft username).
pub fn add_remote(source: &str, value: &str, name: &str, model: &str) -> Res {
    match source {
        "url" => {
            let url = value.trim();
            valid_link(url)?;
            let png = download(url)?;
            add_png(if name.is_empty() { "Skin from link" } else { name }, model, "url", "", url, &png)
        }
        "name" => {
            let (png, m) = mojang_skin(value)?;
            add_png(if name.is_empty() { value.trim() } else { name }, if model.is_empty() { m } else { model }, "name", value.trim(), "", &png)
        }
        _ => Err("Choose a link or a username.".into()),
    }
}

pub fn add_upload(name: &str, model: &str, data: &[u8]) -> Res {
    if data.is_empty() { return Err("That file is empty.".into()); }
    let stem = name.rsplit_once('.').map_or(name, |(a, _)| a);
    add_png(stem, model, "file", "", "", data)
}

/// Opens a native window to choose PNG files, then adds each one. Orbit reads the files itself, so no path comes from
/// the page. Files that aren't valid skins are reported in `errors`; the rest are added.
pub fn pick(model: &str) -> Res {
    let paths = crate::dialogs::pick_png();
    let mut errs: Vec<String> = Vec::new();
    for p in paths {
        let name = Path::new(&p).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Skin".into());
        match std::fs::metadata(&p) {
            Ok(m) if m.len() as usize > MAX_PNG => { errs.push(format!("{name}: that file is too large for a skin (the limit is 256 KB).")); continue; }
            Err(e) => { errs.push(format!("{name}: {e}")); continue; }
            _ => {}
        }
        match std::fs::read(&p) {
            Ok(d) => { if let Err(e) = add_png(&name, model, "file", "", "", &d) { errs.push(format!("{name}: {e}")); } }
            Err(e) => errs.push(format!("{name}: {e}")),
        }
    }
    let mut v = list()?;
    if !errs.is_empty() { v["errors"] = json!(errs); }
    Ok(v)
}

/// A link that is safe to put inside a chat command. SkinsRestorer's upload page hands out either an https link
/// (MineSkin) or an opaque `skinsrestorer-axolotl://` value; both are text for the command, never fetched by Orbit.
fn valid_link(l: &str) -> Res<()> {
    let scheme_ok = (l.starts_with("https://") && https_host(l).is_ok()) || (l.starts_with("skinsrestorer-axolotl://") && l.len() > 24);
    if l.len() > 500 || !scheme_ok || l.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\'' || c == '\\') {
        return Err("Paste the link or command from SkinsRestorer's upload page (it has no spaces or quotes inside the link).".into());
    }
    Ok(())
}

/// The upload page gives a whole command, `/skin url "<link>" slim`. Take the link (and the model) out of it, so either
/// the command or just the link can be pasted.
fn parse_pasted(input: &str) -> (String, Option<&'static str>) {
    let t = input.trim();
    if let (Some(a), Some(b)) = (t.find('"'), t.rfind('"')) {
        if b > a {
            let tail = t[b + 1..].trim().to_lowercase();
            let model = if tail.starts_with("slim") { Some("slim") } else if tail.starts_with("classic") { Some("classic") } else { None };
            return (t[a + 1..b].trim().to_string(), model);
        }
    }
    (t.to_string(), None)
}

pub fn update(id: &str, name: &str, model: &str, link: &str) -> Res {
    clean_id(id)?;
    let (link, pasted_model) = parse_pasted(link);
    let link = link.as_str();
    if !link.is_empty() { valid_link(link)?; }
    let model = pasted_model.unwrap_or_else(|| clean_model(model));
    let g = lock();
    let mut v = load();
    let s = v["skins"].as_array_mut().and_then(|a| a.iter_mut().find(|s| s["id"] == id)).ok_or("That skin doesn't exist.")?;
    s["name"] = json!(clean_name(name));
    s["model"] = json!(model);
    s["link"] = json!(link);
    save(&v)?;
    drop(g);
    list()
}

pub fn select(id: &str) -> Res {
    clean_id(id)?;
    let g = lock();
    let mut v = load();
    if !v["skins"].as_array().map_or(false, |a| a.iter().any(|s| s["id"] == id)) { return Err("That skin doesn't exist.".into()); }
    v["active"] = json!(id);
    save(&v)?;
    drop(g);
    list()
}

pub fn delete(id: &str) -> Res {
    clean_id(id)?;
    let g = lock();
    let mut v = load();
    if let Some(a) = v["skins"].as_array_mut() { a.retain(|s| s["id"] != id); }
    let _ = std::fs::remove_file(dir().join(format!("{id}.png")));
    if v["active"] == id {
        let first = v["skins"].as_array().and_then(|a| a.first()).and_then(|s| s["id"].as_str()).unwrap_or("").to_string();
        v["active"] = json!(first);
    }
    save(&v)?;
    drop(g);
    list()
}

pub fn png(id: &str) -> Res<Vec<u8>> {
    clean_id(id)?;
    std::fs::read(dir().join(format!("{id}.png"))).map_err(|_| "That skin doesn't exist.".to_string())
}

// ---------------------------------------------------------------- showing a local skin to an offline player
//
// An offline player has no skin from Mojang, so the game picks one of its 18 built-in skins from the player's UUID:
// DEFAULT_SKINS[floorMod(uuid.hashCode(), 18)], read from the 26.3 game files (9 slim, then the same 9 wide). Orbit works
// out which one that is for the offline player and puts the chosen skin in a small resource pack under that name. The
// pack is a local file, so nothing is uploaded. It only changes how the player looks to themselves: other players, and
// servers, still see whatever the server gives them, and anyone else whose UUID lands in the same slot sees the skin too.
// Getting a skin onto a server for other players to see needs it signed by Mojang, which only SkinsRestorer's route does.

const DEFAULT_SKIN_NAMES: [&str; 9] = ["alex", "ari", "efe", "kai", "makena", "noor", "steve", "sunny", "zuri"];
/// Minecraft versions whose default-skin files were checked, with the `pack` fields to declare for them.
/// 26.3 is resource pack format 97.1 (version.json in the game jar). Add a line only after checking another version's
/// `DefaultPlayerSkin` and `assets/minecraft/textures/entity/player/` in its jar.
const SKINPACK_MC: &[(&str, &str)] = &[("26.3", r#""min_format": 97, "max_format": 97"#)];
const SKINPACK_FILE: &str = "orbit-skin.zip";
const SKINPACK_STAMP: &str = "orbit-skinpack.stamp";

/// The built-in skin the game shows an offline player with this UUID: ("slim" | "wide", file name such as "noor").
pub fn default_slot(uuid: &str) -> Option<(&'static str, &'static str)> {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 { return None; }
    let msb = u64::from_str_radix(&hex[..16], 16).ok()?;
    let lsb = u64::from_str_radix(&hex[16..], 16).ok()?;
    let hilo = msb ^ lsb;
    let hash = ((hilo >> 32) as i32) ^ (hilo as i32);   // java.util.UUID.hashCode
    let idx = hash.rem_euclid(18) as usize;
    Some((if idx < 9 { "slim" } else { "wide" }, DEFAULT_SKIN_NAMES[idx % 9]))
}

fn build_pack(png: &[u8], model: &str, file: &str, pack_fields: &str) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opt = zip::write::SimpleFileOptions::default();
        z.start_file("pack.mcmeta", opt).ok()?;
        z.write_all(format!("{{\"pack\": {{\"description\": \"Orbit: your skin\", {pack_fields}}}}}").as_bytes()).ok()?;
        z.start_file(format!("assets/minecraft/textures/entity/player/{model}/{file}.png"), opt).ok()?;
        z.write_all(png).ok()?;
        z.finish().ok()?;
    }
    Some(buf.into_inner())
}

/// Adds (`on`) or removes the pack in the instance's options.txt. A line that can't be understood is left alone,
/// so the player's own pack list is never lost.
fn set_pack_enabled(root: &Path, entry: &str, on: bool) {
    const KEY: &str = "resourcePacks:";
    let path = root.join("options.txt");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let idx = lines.iter().position(|l| l.starts_with(KEY));
    let mut list: Vec<String> = match idx {
        Some(i) => match serde_json::from_str::<Vec<String>>(&lines[i][KEY.len()..]) { Ok(v) => v, Err(_) => return },
        None => vec!["vanilla".to_string()],
    };
    let has = list.iter().any(|p| p == entry);
    if on && !has { list.push(entry.to_string()); } else if !on && has { list.retain(|p| p != entry); } else { return; }
    let line = format!("{KEY}{}", serde_json::to_string(&list).unwrap_or_default());
    match idx { Some(i) => lines[i] = line, None => lines.push(line) }
    let _ = std::fs::write(&path, lines.join("\n") + "\n");
}

/// Removes the pack Orbit made (and its switch in options.txt). Does nothing when there isn't one.
fn remove_pack(root: &Path) {
    let zip_path = root.join("resourcepacks").join(SKINPACK_FILE);
    let stamp_path = root.join(SKINPACK_STAMP);
    if zip_path.exists() || stamp_path.exists() {
        let _ = std::fs::remove_file(&zip_path);
        let _ = std::fs::remove_file(&stamp_path);
        set_pack_enabled(root, &format!("file/{SKINPACK_FILE}"), false);
    }
}

/// Removes the Orbit Skin mod, but only if the jar is one of ours byte for byte (never a user's own file), and its settings file.
fn remove_mod(root: &Path) {
    let jar = root.join("mods").join("orbit-skin.jar");
    if let Ok(cur) = std::fs::read(&jar) {
        if MOD_JARS.iter().any(|(_, _, b)| *b == cur.as_slice()) { let _ = std::fs::remove_file(&jar); }
    }
    let _ = std::fs::remove_file(root.join("orbit-skin.json"));
}

/// Skin support is opt in, per instance: `skin_support` in the instance state names the restorer mod the player picked,
/// "skinsrestorer" (SkinsRestorer by SRTeam) or "skinrestorer" (Skin Restorer by Lionarius). Either way Orbit's own Skin mod
/// and resource pack come with it. Absent / "" means off.
pub fn mode_of(state: &Value) -> &'static str {
    match state["skin_support"].as_str() { Some("skinsrestorer") => "skinsrestorer", Some("skinrestorer") => "skinrestorer", _ => "" }
}

/// Run when skin support is switched on or off. An instance that opted in gets the mod and pack; for every other one
/// anything Orbit put there earlier is taken away, so skin support never appears on its own.
pub fn sync(root: &Path, mc: &str, loader: &str, player: &str, mode: &str) {
    if !mode.is_empty() { sync_mod(root, mc, loader); sync_pack(root, mc, player); }
    else { remove_mod(root); remove_pack(root); }
}

/// What the "Add skin support" choice can offer for a loader and game version.
pub fn orbit_has_mod(loader: &str, mc: &str) -> bool { MOD_JARS.iter().any(|(l, m, _)| *l == loader && *m == mc) }
pub fn orbit_has_pack(mc: &str) -> bool { SKINPACK_MC.iter().any(|(m, _)| *m == mc) }
pub fn support_info() -> Value {
    json!({"orbit": MOD_JARS.iter().map(|(l, m, _)| json!({"loader": l, "mc": m})).collect::<Vec<_>>(),
           "pack_mc": SKINPACK_MC.iter().map(|(m, _)| *m).collect::<Vec<_>>()})
}

/// The two restorer mods on Modrinth the player can pick: (mode, Modrinth slug, name shown).
const RESTORERS: [(&str, &str, &str); 2] = [("skinsrestorer", "skinsrestorer", "SkinsRestorer (SRTeam)"), ("skinrestorer", "skinrestorer", "Skin Restorer (Lionarius)")];

/// Switches skin support on an instance to `mode` ("skinsrestorer", "skinrestorer" or "" for off), doing the work now and
/// describing it in the instance's Logs tab. Orbit's Skin mod and resource pack are added with either restorer.
/// Never fails: the returned object says what happened (`ok`, `error`, `notes`), and problems such as "no build for
/// this game version" are written down instead of thrown.
pub fn apply_support(inst: &mut crate::store::Instance, mode: &str, player: &str, log: &mut crate::mods::Log) -> Value {
    let (mc, loader) = (inst.mc(), inst.loader());
    let name = crate::meta::label(&loader);
    let mut lines: Vec<(&str, String)> = vec![];
    let mut notes: Vec<String> = vec![];
    // A restorer mod an earlier choice added goes first (one the player installed themselves is never touched).
    if let Some(pid) = inst.state["skin_support_mod"].as_str().map(String::from) {
        if let Some(m) = inst.mods_mut().remove(&pid) { let _ = std::fs::remove_file(crate::mods::content_path(inst, &m)); lines.push(("INFO", "Removed the restorer mod that skin support had added.".into())); }
    }
    if let Some(o) = inst.state.as_object_mut() { o.remove("skin_support_mod"); }
    let mut ok = true;
    let mut err = String::new();
    if let Some((_, slug, label)) = RESTORERS.iter().find(|(m, _, _)| *m == mode) {
        if loader == "vanilla" { ok = false; err = "Skin support needs a mod loader; this instance is vanilla.".into(); }
        else {
            // 1. Orbit's own mod + resource pack
            inst.state["skin_support"] = json!(mode);
            sync(&inst.root, &mc, &loader, player, mode);
            if orbit_has_mod(&loader, &mc) { lines.push(("INFO", format!("Skin support: added the Orbit Skin mod for {name} {mc}."))); }
            else { let w = format!("Orbit's skin mod has no build for {name} {mc} yet, so it wasn't added."); lines.push(("WARN", w.clone())); notes.push(w); }
            if orbit_has_pack(&mc) { lines.push(("INFO", "Skin support: your active skin is shown to you through a small resource pack (resourcepacks/orbit-skin.zip).".into())); }
            else { let w = format!("The skin resource pack hasn't been checked for Minecraft {mc}, so it wasn't added."); lines.push(("WARN", w.clone())); notes.push(w); }
            // 2. the restorer mod the player picked
            match crate::mods::api_get(&format!("/project/{slug}"), &[]) {
                Err(e) => { ok = false; err = format!("Couldn't look up {label} on Modrinth ({e})."); }
                Ok(meta) if meta.is_null() => { ok = false; err = format!("{label} wasn't found on Modrinth (looked for the project '{slug}')."); }
                Ok(meta) => {
                    let pid = meta["id"].as_str().unwrap_or(slug).to_string();
                    let already = inst.mods().contains_key(&pid);
                    match crate::mods::best_version(&pid, &mc, Some(&loader)) {
                        Err(e) => { ok = false; err = format!("Couldn't look up {label} builds ({e})."); }
                        Ok(None) => { ok = false; err = format!("{label} has no build for {name} {mc}."); }
                        Ok(Some(_)) => {
                            let mut seen = std::collections::HashSet::new();
                            match crate::mods::install_project_with(inst, &pid, None, true, &mut seen, "mod", log) {
                                Ok(()) if inst.mods().contains_key(&pid) => {
                                    if !already { inst.state["skin_support_mod"] = json!(pid); }
                                    lines.push(("INFO", format!("Skin support: {label} {}.", if already { "was already installed" } else { "added" })));
                                }
                                Ok(()) => { ok = false; err = format!("{label} wasn't installed (already present from another source, or its build vanished)."); }
                                Err(e) => { ok = false; err = format!("{label} couldn't be installed ({e})."); }
                            }
                        }
                    }
                }
            }
        }
    } else {
        if let Some(o) = inst.state.as_object_mut() { o.remove("skin_support"); }
        sync(&inst.root, &mc, &loader, player, "");
        lines.push(("INFO", "Skin support turned off.".into()));
    }
    if !ok { lines.push(("ERROR", err.clone())); if loader == "vanilla" { if let Some(o) = inst.state.as_object_mut() { o.remove("skin_support"); } } }
    let _ = inst.save();
    crate::store::setup_log(&inst.root, &lines);
    json!({"requested": mode != "", "mode": mode, "ok": ok, "error": err, "notes": notes})
}

/// When skin support is switched on: makes the active skin the one an offline player sees, through a resource pack in the instance.
/// With no active skin, a skin that isn't 64x64 (the old 64x32 layout can't be used as a plain texture), or a Minecraft
/// version that hasn't been checked, any pack Orbit made is removed. The pack is only switched on in options.txt when it
/// is created or the skin changes, so turning it off in the game stays off. Best effort.
pub fn sync_pack(root: &Path, mc: &str, player: &str) {
    use sha1::{Digest, Sha1};
    let zip_path = root.join("resourcepacks").join(SKINPACK_FILE);
    let stamp_path = root.join(SKINPACK_STAMP);
    let entry = format!("file/{SKINPACK_FILE}");
    let remove = || remove_pack(root);
    let Some((_, fields)) = SKINPACK_MC.iter().find(|(m, _)| *m == mc) else { return remove() };
    let skin = {
        let _g = lock();
        let v = load();
        let id = v["active"].as_str().unwrap_or("").to_string();
        v["skins"].as_array().and_then(|a| a.iter().find(|s| s["id"] == id.as_str()).cloned())
    };
    let Some(skin) = skin else { return remove() };
    let Some(id) = skin["id"].as_str().filter(|i| clean_id(i).is_ok()) else { return remove() };
    let Ok(png) = std::fs::read(dir().join(format!("{id}.png"))) else { return remove() };
    if check_png(&png) != Ok((64, 64)) { return remove() }
    let Some((model, file)) = default_slot(&crate::launcher::offline_uuid(if player.is_empty() { "Player" } else { player })) else { return remove() };
    let stamp = hex::encode(Sha1::digest([png.as_slice(), model.as_bytes(), file.as_bytes(), fields.as_bytes()].concat()));
    if zip_path.exists() && std::fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str()) { return; }   // already up to date
    let Some(bytes) = build_pack(&png, model, file, fields) else { return };
    if std::fs::create_dir_all(root.join("resourcepacks")).is_err() || std::fs::write(&zip_path, bytes).is_err() { return; }
    let _ = std::fs::write(&stamp_path, &stamp);
    set_pack_enabled(root, &entry, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut d = PNG_MAGIC.to_vec();
        d.extend_from_slice(&[0, 0, 0, 13]);
        d.extend_from_slice(b"IHDR");
        d.extend_from_slice(&w.to_be_bytes());
        d.extend_from_slice(&h.to_be_bytes());
        d.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        d
    }

    #[test]
    fn accepts_the_two_skin_sizes_only() {
        assert_eq!(check_png(&png_header(64, 64)), Ok((64, 64)));
        assert_eq!(check_png(&png_header(64, 32)), Ok((64, 32)));
        assert!(check_png(&png_header(128, 128)).is_err());
        assert!(check_png(b"not a png at all, not a png at all, not a png").is_err());
    }

    #[test]
    fn only_public_https_links_are_fetched() {
        assert!(https_host("http://example.com/a.png").is_err());
        assert!(https_host("https://user@example.com/a.png").is_err());
        assert!(https_host("https://example.com:8080/a.png").is_err());
        assert_eq!(https_host("https://Example.com/a.png?x=1").unwrap(), "example.com");
        assert!(private_ip("127.0.0.1".parse().unwrap()));
        assert!(private_ip("192.168.1.5".parse().unwrap()));
        assert!(private_ip("::1".parse().unwrap()));
        assert!(!private_ip("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn links_in_commands_cannot_carry_extra_text() {
        assert!(valid_link("https://example.com/skin.png").is_ok());
        assert!(valid_link("https://example.com/a b.png").is_err());
        assert!(valid_link("https://example.com/a\"; /op me.png").is_err());
    }

    #[test]
    fn a_pasted_command_gives_its_link_and_model() {
        let (l, m) = parse_pasted("/skin url \"https://minesk.in/abc123\" slim");
        assert_eq!((l.as_str(), m), ("https://minesk.in/abc123", Some("slim")));
        let (l, m) = parse_pasted("  https://minesk.in/abc123  ");
        assert_eq!((l.as_str(), m), ("https://minesk.in/abc123", None));
        assert!(valid_link("skinsrestorer-axolotl://abcdef123456789012345678").is_ok());
        assert!(valid_link("skinsrestorer-axolotl://x y").is_err());
    }

    #[test]
    fn default_skin_slot_matches_the_game() {
        // Values from java.util.UUID.hashCode and Math.floorMod(h, 18) on Orbit's offline UUIDs.
        let slot = |n: &str| default_slot(&crate::launcher::offline_uuid(n)).unwrap();
        assert_eq!(slot("PWR_Unknown"), ("wide", "zuri"));      // 17
        assert_eq!(slot("PWR_panda"), ("wide", "kai"));         // 12
        assert_eq!(slot("Notch"), ("slim", "makena"));          // 4, from a negative hash
        assert_eq!(slot("jeb_"), ("slim", "ari"));              // 1, from a negative hash
        assert_eq!(slot("Player"), ("wide", "makena"));        // 13
        assert_eq!(default_slot("00000000-0000-0000-0000-000000000000"), Some(("slim", "alex")));
        assert_eq!(default_slot("nonsense"), None);
    }

    #[test]
    fn the_pack_holds_the_skin_under_the_right_name() {
        let png = png_header(64, 64);
        let bytes = build_pack(&png, "wide", "zuri", SKINPACK_MC[0].1).unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut meta = String::new();
        std::io::Read::read_to_string(&mut z.by_name("pack.mcmeta").unwrap(), &mut meta).unwrap();
        assert!(serde_json::from_str::<Value>(&meta).is_ok());
        let mut tex = Vec::new();
        std::io::Read::read_to_end(&mut z.by_name("assets/minecraft/textures/entity/player/wide/zuri.png").unwrap(), &mut tex).unwrap();
        assert_eq!(tex, png);
    }

    #[test]
    fn options_txt_keeps_the_players_own_packs() {
        let d = std::env::temp_dir().join(format!("orbit-skinpack-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("options.txt"), "lang:en_us\nresourcePacks:[\"vanilla\",\"file/mine.zip\"]\nfov:0.5\n").unwrap();
        set_pack_enabled(&d, "file/orbit-skin.zip", true);
        let t = std::fs::read_to_string(d.join("options.txt")).unwrap();
        assert!(t.contains("resourcePacks:[\"vanilla\",\"file/mine.zip\",\"file/orbit-skin.zip\"]") && t.contains("lang:en_us") && t.contains("fov:0.5"));
        set_pack_enabled(&d, "file/orbit-skin.zip", true);            // already there: unchanged
        assert_eq!(std::fs::read_to_string(d.join("options.txt")).unwrap(), t);
        set_pack_enabled(&d, "file/orbit-skin.zip", false);
        assert!(std::fs::read_to_string(d.join("options.txt")).unwrap().contains("resourcePacks:[\"vanilla\",\"file/mine.zip\"]"));
        std::fs::write(d.join("options.txt"), "resourcePacks:not json\n").unwrap();
        set_pack_enabled(&d, "file/orbit-skin.zip", true);            // can't be understood: left alone
        assert_eq!(std::fs::read_to_string(d.join("options.txt")).unwrap(), "resourcePacks:not json\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn skin_support_is_off_unless_chosen() {
        assert_eq!(mode_of(&json!({})), "");
        assert_eq!(mode_of(&json!({"skin_support": "bogus"})), "");
        assert_eq!(mode_of(&json!({"skin_support": "skinsrestorer"})), "skinsrestorer");
        assert_eq!(mode_of(&json!({"skin_support": "skinrestorer"})), "skinrestorer");
        assert!(orbit_has_mod("fabric", "26.3") && !orbit_has_mod("fabric", "26.4") && !orbit_has_mod("forge", "26.3"));
    }

    #[test]
    fn an_instance_that_did_not_opt_in_loses_orbits_files_but_not_the_users_own_jar() {
        let d = std::env::temp_dir().join(format!("orbit-skinoff-{}", rand::random::<u64>()));
        std::fs::create_dir_all(d.join("mods")).unwrap();
        std::fs::write(d.join("mods").join("orbit-skin.jar"), MOD_JARS[0].2).unwrap();
        std::fs::write(d.join("orbit-skin.json"), "{}").unwrap();
        sync(&d, "26.3", "fabric", "Player", "");
        assert!(!d.join("mods").join("orbit-skin.jar").exists() && !d.join("orbit-skin.json").exists());
        std::fs::write(d.join("mods").join("orbit-skin.jar"), b"someone's own file").unwrap();
        sync(&d, "26.3", "fabric", "Player", "");
        assert!(d.join("mods").join("orbit-skin.jar").exists());
        sync(&d, "26.3", "fabric", "Player", "skinrestorer");   // opted in: ours is written over only when it is missing or ours
        assert!(d.join("mods").join("orbit-skin.jar").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ids_are_hex_only() {
        assert!(clean_id("0123abcdef").is_ok());
        assert!(clean_id("../../etc/passwd").is_err());
        assert!(clean_id("").is_err());
    }
}

/// When skin support is switched on: puts the bundled Orbit Skin mod in `mods/` for an instance whose loader and Minecraft
/// version have a jar (`MOD_JARS`), and lets it offer the active skin in chat: with an active skin that has a command,
/// `orbit-skin.json` is written to the instance folder. With no usable skin the file is removed, so the mod stays quiet.
/// An Orbit Skin jar left in `mods/` for a different loader or version is removed too, so it can't stop the game
/// loading. Best effort.
pub fn sync_mod(root: &Path, mc: &str, loader: &str) {
    let file = root.join("orbit-skin.json");
    let jar = root.join("mods").join("orbit-skin.jar");
    let Some(bytes) = MOD_JARS.iter().find(|(l, m, _)| *l == loader && *m == mc).map(|(_, _, b)| *b) else {
        // Not a supported combination. Only touch the jar if it is one of ours (byte for byte), never a user's own file.
        if let Ok(cur) = std::fs::read(&jar) {
            if MOD_JARS.iter().any(|(_, _, b)| *b == cur.as_slice()) { let _ = std::fs::remove_file(&jar); let _ = std::fs::remove_file(&file); }
        }
        return;
    };
    // The jar goes in now, whether or not a skin is active yet. Only a missing file or an older copy of ours is written;
    // a file of the same name that is not one of ours is the user's own and stays.
    let cur = std::fs::read(&jar).ok();
    let ours = cur.as_deref().map(|c| MOD_JARS.iter().any(|(_, _, b)| *b == c)).unwrap_or(true);
    if ours && cur.as_deref() != Some(bytes) {
        if std::fs::create_dir_all(root.join("mods")).is_err() || std::fs::write(&jar, bytes).is_err() { return; }
    }
    let active = {
        let _g = lock();
        let v = load();
        let id = v["active"].as_str().unwrap_or("").to_string();
        v["skins"].as_array().and_then(|a| a.iter().find(|s| s["id"] == id.as_str()).cloned())
    };
    // One command per mod. The Orbit Skin mod picks the one that matches what the server has.
    let ok = |v: Value| -> Option<String> {
        v.as_str().map(|c| c.trim_start_matches('/').to_string()).filter(|c| c.len() <= 700 && c.starts_with("skin "))   // the mod only accepts `skin ...` commands
    };
    let Some((name, sr, rs)) = active.and_then(|s| {
        let (sr, rs) = (ok(command_for(&s)), ok(command_for_mod(&s)));
        if sr.is_none() && rs.is_none() { return None; }
        Some((clean_name(s["name"].as_str().unwrap_or("")), sr, rs))
    }) else { let _ = std::fs::remove_file(&file); return };
    let mut cmds = serde_json::Map::new();
    if let Some(c) = &sr { cmds.insert("skinsrestorer".into(), json!(c)); }
    if let Some(c) = &rs { cmds.insert("skinrestorer".into(), json!(c)); }
    let first = sr.clone().or(rs.clone()).unwrap_or_default();
    // `command` stays for older copies of the mod, which only read that field.
    let _ = std::fs::write(&file, json!({"version": 2, "name": name, "command": first, "commands": cmds}).to_string());
}
