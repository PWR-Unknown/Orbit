//! Safety nets: world backups, mod snapshots and the recycle bin.
//!
//! Backups and snapshots are the same thing underneath: a zip with a small manifest (`orbit-backup.json`) that says what
//! it holds. A *backup* holds world folders; a *snapshot* holds the loose files of the content folders (mods, resource
//! packs, ...) plus the file Orbit tracks them in, and optionally the worlds. One restore routine serves both.
//! Everything lives in `<data>/backups/<instances|servers>/<id>/<worlds|snapshots>/<unix time>_<reason>.zip`, outside the
//! instance, so duplicating an instance doesn't copy its backups and they outlive it.
//!
//! The recycle bin moves a deleted instance / server into `.trash/` next to the others (same drive, so it is instant)
//! and removes it for good after `trash_days` (Settings, default 7; 0 = delete immediately, as before).
use crate::api::{Out, Req};
use crate::util::Res;
use crate::{launcher, servers, store};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MANIFEST: &str = "orbit-backup.json";
pub const SAFETY_FILE: &str = "orbit-safety.json";
const TRASH_META: &str = ".orbit-trash.json";
const SKIP_FILES: [&str; 1] = ["session.lock"];
const CONTENT_DIRS: [&str; 5] = ["mods", "plugins", "resourcepacks", "shaderpacks", "datapacks"];
const STATE_FILES: [&str; 2] = [store::STATE_NAME, "orbit-content.json"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind { Instance, Server }

impl Kind {
    pub fn word(self) -> &'static str { match self { Kind::Instance => "instances", Kind::Server => "servers" } }
    fn name(self) -> &'static str { match self { Kind::Instance => "instance", Kind::Server => "server" } }
}

/// One instance or server, as far as backups are concerned.
#[derive(Clone, Debug)]
pub struct Target { pub kind: Kind, pub id: String, pub root: PathBuf }

impl Target {
    pub fn instance(id: &str) -> Res<Target> {
        if !store::valid_id(id) { return Err("bad instance id".into()); }
        let root = store::inst_dir().join(id);
        if !root.join(store::STATE_NAME).is_file() { return Err("Instance not found".into()); }
        Ok(Target { kind: Kind::Instance, id: id.into(), root })
    }

    pub fn server(name: &str) -> Res<Target> {
        let root = servers::server_root(name)?;
        Ok(Target { kind: Kind::Server, id: name.into(), root })
    }

    pub fn of(kind: Kind, id: &str) -> Res<Target> { match kind { Kind::Instance => Target::instance(id), Kind::Server => Target::server(id) } }

    pub fn store_dir(&self, sub: &str) -> PathBuf { stores_root(self.kind, &self.id).join(sub) }

    pub fn running(&self) -> bool {
        match self.kind {
            Kind::Instance => launcher::instance_busy(&self.id),
            Kind::Server => servers::status(&self.id, &self.root)["running"] == true,
        }
    }

    fn busy_msg(&self, doing: &str) -> String {
        match self.kind { Kind::Instance => format!("Close the game before {doing}."), Kind::Server => format!("Stop the server before {doing}.") }
    }

    /// Existing world folders, relative to the root: "saves/My World" for an instance, "world", "world_nether"... for a server.
    pub fn worlds(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        match self.kind {
            Kind::Instance => {
                if let Ok(rd) = std::fs::read_dir(self.root.join("saves")) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() && (p.join("level.dat").is_file() || p.join("region").is_dir()) { out.push(format!("saves/{}", e.file_name().to_string_lossy())); }
                    }
                }
            }
            Kind::Server => {
                let props = servers::read_properties(&self.root);
                let lvl = props.get("level-name").and_then(|v| v.as_str()).map(str::trim).filter(|n| plain_name(n)).unwrap_or("world").to_string();
                for n in [lvl.clone(), format!("{lvl}_nether"), format!("{lvl}_the_end")] {
                    if self.root.join(&n).is_dir() { out.push(n); }
                }
            }
        }
        out.sort();
        out
    }

    /// The content folders a snapshot covers (relative), and the file(s) that track what is in them.
    fn snapshot_layout(&self) -> Res<(Vec<String>, Vec<String>)> {
        match self.kind {
            Kind::Instance => Ok((["mods", "resourcepacks", "shaderpacks", "datapacks"].iter().map(|s| s.to_string()).collect(), vec![store::STATE_NAME.to_string()])),
            Kind::Server => {
                let egg = servers::detect_egg(&self.root);
                let k = servers::content_kind(&self.root, &egg).ok_or("This server has no mods or plugins to take a snapshot of.")?;
                Ok((vec![k.to_string()], vec!["orbit-content.json".to_string()]))
            }
        }
    }
}

fn plain_name(n: &str) -> bool {
    !n.is_empty() && Path::new(n).components().count() == 1 && matches!(Path::new(n).components().next(), Some(std::path::Component::Normal(_)))
}

pub fn stores_root(kind: Kind, id: &str) -> PathBuf { store::data_home().join("backups").join(kind.word()).join(id) }

// ---------------------------------------------------------------- per-target settings

/// `orbit-safety.json` in the instance / server folder (its own file, so it can't be overwritten by the many things
/// that rewrite the instance's main state file): {auto, keep, snap_keep, schedule_hours}.
pub fn config(root: &Path) -> Value {
    let v: Value = std::fs::read_to_string(root.join(SAFETY_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    json!({
        "auto": v["auto"].as_bool().unwrap_or(false),
        "keep": v["keep"].as_i64().unwrap_or(5).clamp(1, 50),
        "snap_keep": v["snap_keep"].as_i64().unwrap_or(5).clamp(1, 20),
        "schedule_hours": v["schedule_hours"].as_i64().unwrap_or(0).clamp(0, 168),
    })
}

fn set_config(root: &Path, b: &Value) -> Res {
    let mut c = config(root);
    if let Some(a) = b["auto"].as_bool() { c["auto"] = json!(a); }
    if let Some(n) = b["keep"].as_i64() { c["keep"] = json!(n.clamp(1, 50)); }
    if let Some(n) = b["snap_keep"].as_i64() { c["snap_keep"] = json!(n.clamp(1, 20)); }
    if let Some(n) = b["schedule_hours"].as_i64() { c["schedule_hours"] = json!(n.clamp(0, 168)); }
    std::fs::write(root.join(SAFETY_FILE), c.to_string()).map_err(|e| e.to_string())?;
    Ok(c)
}

// ---------------------------------------------------------------- zip writing

static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Only one backup / restore of the same instance or server at a time.
struct Guard(String);
impl Drop for Guard {
    fn drop(&mut self) { if let Some(s) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() { s.remove(&self.0); } }
}
fn acquire(t: &Target) -> Res<Guard> {
    let key = format!("{}:{}", t.kind.word(), t.id);
    let mut g = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if !g.get_or_insert_with(HashSet::new).insert(key.clone()) { return Err(format!("A backup or restore of this {} is already in progress.", t.kind.name())); }
    Ok(Guard(key))
}

fn opts() -> zip::write::SimpleFileOptions {
    zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(1))
}

fn add_file<W: Write + std::io::Seek>(z: &mut zip::ZipWriter<W>, path: &Path, name: &str, skipped: &mut u64) -> Res<()> {
    let Ok(mut f) = std::fs::File::open(path) else { *skipped += 1; return Ok(()) };   // locked or vanished: leave it out
    let big = f.metadata().map(|m| m.len() > 3_900_000_000).unwrap_or(false);
    z.start_file(name, opts().large_file(big)).map_err(|e| e.to_string())?;
    std::io::copy(&mut f, z).map_err(|e| format!("Couldn't read {name}: {e}"))?;
    Ok(())
}

fn add_tree<W: Write + std::io::Seek>(z: &mut zip::ZipWriter<W>, root: &Path, rel: &str, skipped: &mut u64) -> Res<()> {
    let Ok(rd) = std::fs::read_dir(root.join(rel)) else { return Ok(()) };
    let mut any = false;
    for e in rd.flatten() {
        any = true;
        let Ok(ft) = e.file_type() else { continue };
        let fname = e.file_name().to_string_lossy().into_owned();
        let child = format!("{rel}/{fname}");
        if ft.is_symlink() { continue; }
        if ft.is_dir() { add_tree(z, root, &child, skipped)?; }
        else if ft.is_file() && !SKIP_FILES.contains(&fname.as_str()) { add_file(z, &e.path(), &child, skipped)?; }
    }
    if !any { z.add_directory(format!("{rel}/"), opts()).map_err(|e| e.to_string())?; }
    Ok(())
}

struct Spec { reason: String, worlds: Vec<String>, file_dirs: Vec<String>, state: Vec<String> }

/// Builds one zip in `sub` ("worlds" | "snapshots") and returns its file name. Does not prune.
fn make(t: &Target, sub: &str, spec: &Spec) -> Res<String> {
    let dir = t.store_dir(sub);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Can't create the backup folder: {e}"))?;
    let mut ts = store::now() as u64;
    let mut name = format!("{ts}_{}.zip", spec.reason);
    while dir.join(&name).exists() { ts += 1; name = format!("{ts}_{}.zip", spec.reason); }
    let dest = dir.join(&name);
    let part = dir.join(format!("{name}.part"));
    let built = (|| -> Res<u64> {
        let f = std::fs::File::create(&part).map_err(|e| format!("Can't write the backup: {e}"))?;
        let mut z = zip::ZipWriter::new(std::io::BufWriter::new(f));
        let man = json!({"v": 1, "reason": spec.reason, "created": ts, "kind": if sub == "snapshots" { "snapshot" } else { "worlds" },
            "worlds": spec.worlds, "file_dirs": spec.file_dirs, "state": spec.state});
        z.start_file(MANIFEST, opts()).map_err(|e| e.to_string())?;
        z.write_all(man.to_string().as_bytes()).map_err(|e| e.to_string())?;
        let mut skipped = 0;
        for w in &spec.worlds { add_tree(&mut z, &t.root, w, &mut skipped)?; }
        for d in &spec.file_dirs {
            if let Ok(rd) = std::fs::read_dir(t.root.join(d)) {
                for e in rd.flatten() {
                    if e.file_type().map(|f| f.is_file()).unwrap_or(false) { add_file(&mut z, &e.path(), &format!("{d}/{}", e.file_name().to_string_lossy()), &mut skipped)?; }
                }
            }
        }
        for s in &spec.state { if t.root.join(s).is_file() { add_file(&mut z, &t.root.join(s), s, &mut skipped)?; } }
        z.finish().map_err(|e| e.to_string())?.flush().map_err(|e| e.to_string())?;
        Ok(skipped)
    })();
    match built {
        Ok(_) => { std::fs::rename(&part, &dest).map_err(|e| e.to_string())?; Ok(name) }
        Err(e) => { let _ = std::fs::remove_file(&part); Err(e) }
    }
}

fn valid_file_id(id: &str) -> bool {
    id.ends_with(".zip") && id.len() < 80 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.') && !id.contains("..")
}

fn parse_id(id: &str) -> (u64, String) {
    let stem = id.trim_end_matches(".zip");
    let (ts, reason) = stem.split_once('_').unwrap_or((stem, "manual"));
    (ts.parse().unwrap_or(0), reason.to_string())
}

fn read_manifest<R: Read + std::io::Seek>(z: &mut zip::ZipArchive<R>) -> Value {
    let mut s = String::new();
    match z.by_name(MANIFEST) { Ok(mut f) => { let _ = f.read_to_string(&mut s); } Err(_) => return json!({}) }
    serde_json::from_str(&s).unwrap_or(json!({}))
}

/// Backups / snapshots of one kind, newest first.
pub fn list(t: &Target, sub: &str) -> Vec<Value> {
    let mut v: Vec<(u64, Value)> = vec![];
    if let Ok(rd) = std::fs::read_dir(t.store_dir(sub)) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            if !valid_file_id(&id) { continue; }
            let (ts, reason) = parse_id(&id);
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            let man = std::fs::File::open(e.path()).ok().and_then(|f| zip::ZipArchive::new(f).ok()).map(|mut z| read_manifest(&mut z)).unwrap_or(json!({}));
            let worlds: Vec<String> = man["worlds"].as_array().into_iter().flatten().filter_map(|w| w.as_str()).map(|w| w.rsplit('/').next().unwrap_or(w).to_string()).collect();
            v.push((ts, json!({"id": id, "ts": ts, "reason": reason, "size": size, "worlds": worlds})));
        }
    }
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|x| x.1).collect()
}

fn prune(t: &Target, sub: &str, keep: usize) {
    for old in list(t, sub).into_iter().skip(keep) {
        if let Some(id) = old["id"].as_str() { let _ = std::fs::remove_file(t.store_dir(sub).join(id)); }
    }
}

/// The newest modification time (unix seconds) of a world's save data: level.dat and the region files.
fn world_mtime(w: &Path) -> u64 {
    let secs = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let mut newest = secs(&w.join("level.dat"));
    for sub in ["region", "DIM-1/region", "DIM1/region"] {
        if let Ok(rd) = std::fs::read_dir(w.join(sub)) { for e in rd.flatten().take(8000) { newest = newest.max(secs(&e.path())); } }
    }
    newest
}

fn changed_since(t: &Target, worlds: &[String], ts: u64) -> bool { worlds.iter().any(|w| world_mtime(&t.root.join(w)) > ts) }

// ---------------------------------------------------------------- creating

/// A backup of the world folders. `only` = one world's folder name. A running server is told to flush and pause saving first.
pub fn backup_worlds(t: &Target, reason: &str, only: Option<&str>) -> Res<Value> {
    let _g = acquire(t)?;
    let mut worlds = t.worlds();
    if let Some(o) = only.filter(|o| !o.is_empty()) { worlds.retain(|w| w.rsplit('/').next() == Some(o) || w == o); }
    if worlds.is_empty() { return Err(if only.is_some() { "That world wasn't found.".into() } else { "There are no worlds to back up yet.".to_string() }); }
    let live = t.kind == Kind::Server && t.running();
    if live { let _ = servers::send_command(&t.id, "save-off"); let _ = servers::send_command(&t.id, "save-all flush"); std::thread::sleep(std::time::Duration::from_secs(3)); }
    let r = make(t, "worlds", &Spec { reason: reason.into(), worlds: worlds.clone(), file_dirs: vec![], state: vec![] });
    if live { let _ = servers::send_command(&t.id, "save-on"); }
    let name = r?;
    prune(t, "worlds", config(&t.root)["keep"].as_i64().unwrap_or(5) as usize);
    Ok(json!({"id": name, "worlds": worlds.len()}))
}

/// A snapshot of the content folders (mods, packs, ...) and what Orbit knows about them; `with_worlds` adds the worlds.
pub fn snapshot(t: &Target, reason: &str, with_worlds: bool) -> Res<Value> {
    let _g = acquire(t)?;
    let (file_dirs, state) = t.snapshot_layout()?;
    let worlds = if with_worlds { t.worlds() } else { vec![] };
    let name = make(t, "snapshots", &Spec { reason: reason.into(), worlds, file_dirs, state })?;
    prune(t, "snapshots", config(&t.root)["snap_keep"].as_i64().unwrap_or(5) as usize);
    Ok(json!({"id": name}))
}

/// Before the game starts: a backup if this instance asks for them and its worlds changed since the last one.
pub fn auto_instance(iid: &str) -> Option<String> {
    let t = Target::instance(iid).ok()?;
    if config(&t.root)["auto"] != true { return None; }
    auto(&t, "launch")
}

/// Before a server starts, or on its schedule.
pub fn auto_server(name: &str, reason: &str) -> Option<String> {
    let t = Target::server(name).ok()?;
    if reason == "start" && config(&t.root)["auto"] != true { return None; }
    auto(&t, if reason == "start" { "launch" } else { "schedule" })
}

fn auto(t: &Target, reason: &str) -> Option<String> {
    let worlds = t.worlds();
    if worlds.is_empty() { return None; }
    let last = list(t, "worlds").first().and_then(|b| b["ts"].as_u64()).unwrap_or(0);
    if last > 0 && !changed_since(t, &worlds, last) { return None; }          // nothing new to protect
    Some(match backup_worlds(t, reason, None) { Ok(_) => "Backed up the worlds.".to_string(), Err(e) => format!("Couldn't back up the worlds: {e}") })
}

/// Called every minute by the server scheduler: servers with a backup schedule that are due get one.
pub fn scheduled_servers() {
    let Ok(rd) = std::fs::read_dir(servers::servers_dir()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !e.path().is_dir() { continue; }
        let hours = config(&e.path())["schedule_hours"].as_i64().unwrap_or(0);
        if hours <= 0 { continue; }
        let Ok(t) = Target::server(&name) else { continue };
        let last = list(&t, "worlds").first().and_then(|b| b["ts"].as_u64()).unwrap_or(0);
        if (store::now() as u64).saturating_sub(last) < hours as u64 * 3600 { continue; }
        std::thread::spawn(move || { auto_server(&name, "schedule"); });
    }
}

// ---------------------------------------------------------------- restoring

fn rename_logged(journal: &mut Vec<(PathBuf, PathBuf)>, from: &Path, to: &Path) -> Res<()> {
    if let Some(p) = to.parent() { std::fs::create_dir_all(p).map_err(|e| e.to_string())?; }
    std::fs::rename(from, to).map_err(|e| format!("Couldn't move {}: {e}", from.file_name().unwrap_or_default().to_string_lossy()))?;
    journal.push((from.to_path_buf(), to.to_path_buf()));
    Ok(())
}

fn top_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|rd| rd.flatten().filter(|e| e.file_type().map(|f| f.is_file()).unwrap_or(false)).map(|e| e.path()).collect()).unwrap_or_default()
}

fn str_list(v: &Value) -> Vec<String> { v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect() }

/// Puts a backup or snapshot back. What is about to be replaced is saved first (reason "pre-restore"), the new files are
/// unpacked next to the old ones and swapped in with renames, and everything is rolled back if a swap fails.
pub fn restore(t: &Target, sub: &str, id: &str) -> Res {
    if t.running() { return Err(t.busy_msg("restoring")); }
    if !valid_file_id(id) { return Err("Unknown backup.".into()); }
    let zpath = t.store_dir(sub).join(id);
    if !zpath.is_file() { return Err("That backup no longer exists.".into()); }
    let _g = acquire(t)?;
    let mut z = zip::ZipArchive::new(std::fs::File::open(&zpath).map_err(|e| e.to_string())?).map_err(|_| "That backup file is damaged.".to_string())?;
    let man = read_manifest(&mut z);
    if man["v"].as_i64() != Some(1) { return Err("That backup wasn't made by Orbit, or is damaged.".into()); }
    let worlds = str_list(&man["worlds"]);
    let file_dirs = str_list(&man["file_dirs"]);
    let state = str_list(&man["state"]);
    let allowed_world = |w: &str| match t.kind {
        Kind::Instance => w.strip_prefix("saves/").map(plain_name).unwrap_or(false),
        Kind::Server => plain_name(w),
    };
    if !worlds.iter().all(|w| allowed_world(w)) || !file_dirs.iter().all(|d| CONTENT_DIRS.contains(&d.as_str())) || !state.iter().all(|s| STATE_FILES.contains(&s.as_str())) {
        return Err("That backup lists folders Orbit won't restore.".into());
    }
    // 1. keep what is about to be replaced
    let existing: Vec<String> = worlds.iter().filter(|w| t.root.join(w).is_dir()).cloned().collect();
    let pre = if !existing.is_empty() || !file_dirs.is_empty() || !state.is_empty() {
        Some(make(t, sub, &Spec { reason: "pre-restore".into(), worlds: existing, file_dirs: file_dirs.clone(), state: state.clone() })?)
    } else { None };
    // 2. unpack beside the live files
    let stage = t.root.join(format!(".orbit-restore-{:08x}", rand::random::<u32>()));
    let (new, old) = (stage.join("new"), stage.join("old"));
    let unpacked = (|| -> Res<()> {
        std::fs::create_dir_all(&new).map_err(|e| e.to_string())?;
        for i in 0..z.len() {
            let mut f = z.by_index(i).map_err(|e| e.to_string())?;
            let Some(rel) = f.enclosed_name() else { continue };
            let r = rel.to_string_lossy().replace('\\', "/");
            if r == MANIFEST { continue; }
            let ok = worlds.iter().any(|w| r == *w || r.starts_with(&format!("{w}/")))
                || file_dirs.iter().any(|d| r.strip_prefix(&format!("{d}/")).map(|x| !x.contains('/') && !x.is_empty()).unwrap_or(false))
                || state.iter().any(|s| r == *s);
            if !ok { continue; }
            let out = new.join(&rel);
            if f.is_dir() { std::fs::create_dir_all(&out).map_err(|e| e.to_string())?; continue; }
            if let Some(p) = out.parent() { std::fs::create_dir_all(p).map_err(|e| e.to_string())?; }
            let mut o = std::fs::File::create(&out).map_err(|e| e.to_string())?;
            std::io::copy(&mut f, &mut o).map_err(|e| format!("Couldn't unpack the backup: {e}"))?;
        }
        Ok(())
    })();
    if let Err(e) = unpacked { let _ = std::fs::remove_dir_all(&stage); return Err(e); }
    // 3. swap, with a journal so a failure puts everything back
    let mut journal: Vec<(PathBuf, PathBuf)> = vec![];
    let swapped = (|| -> Res<()> {
        for w in &worlds {
            let live = t.root.join(w);
            if live.exists() { rename_logged(&mut journal, &live, &old.join(w))?; }
            if new.join(w).exists() { rename_logged(&mut journal, &new.join(w), &live)?; }
        }
        for d in &file_dirs {
            std::fs::create_dir_all(t.root.join(d)).map_err(|e| e.to_string())?;
            for f in top_files(&t.root.join(d)) { rename_logged(&mut journal, &f, &old.join(d).join(f.file_name().unwrap()))?; }
            for f in top_files(&new.join(d)) { rename_logged(&mut journal, &f, &t.root.join(d).join(f.file_name().unwrap()))?; }
        }
        for s in &state {
            if t.root.join(s).is_file() { rename_logged(&mut journal, &t.root.join(s), &old.join(s))?; }
            if new.join(s).is_file() { rename_logged(&mut journal, &new.join(s), &t.root.join(s))?; }
        }
        Ok(())
    })();
    if let Err(e) = swapped {
        for (from, to) in journal.iter().rev() { let _ = std::fs::rename(to, from); }
        let _ = std::fs::remove_dir_all(&stage);
        return Err(format!("{e}. Nothing was changed."));
    }
    let _ = std::fs::remove_dir_all(&stage);
    drop(_g);
    let keep = config(&t.root)[if sub == "snapshots" { "snap_keep" } else { "keep" }].as_i64().unwrap_or(5) as usize;
    prune(t, sub, keep);
    Ok(json!({"ok": true, "pre_restore": pre}))
}

pub fn delete(t: &Target, sub: &str, id: &str) -> Res {
    if !valid_file_id(id) { return Err("Unknown backup.".into()); }
    std::fs::remove_file(t.store_dir(sub).join(id)).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true}))
}

// ---------------------------------------------------------------- HTTP

/// /api/instances/<id>/(backups|snapshots)/...  and  /api/servers/<name>/(backups|snapshots)/...
pub fn route(t: &Target, act: &str, sub: &[String], r: &Req) -> Result<Out, String> {
    let (m, b) = (r.method, &r.body);
    let store_sub = if act == "snapshots" { "snapshots" } else { "worlds" };
    let state = |t: &Target| -> Res {
        Ok(json!({"items": list(t, store_sub), "config": config(&t.root), "worlds": t.worlds().iter().map(|w| w.rsplit('/').next().unwrap_or(w).to_string()).collect::<Vec<_>>(),
                  "running": t.running(), "dir": t.store_dir(store_sub).to_string_lossy()}))
    };
    let j = |v: Res| v.map(Out::Json);
    match (m, sub.first().map(|s| s.as_str()).unwrap_or("")) {
        ("GET", "") => j(state(t)),
        ("POST", "") => {
            if t.running() && t.kind == Kind::Instance && act == "backups" { /* a running game keeps saving; the backup is still useful */ }
            if act == "snapshots" { snapshot(t, "manual", b["worlds"] == true)?; }
            else { backup_worlds(t, "manual", b["world"].as_str())?; }
            j(state(t))
        }
        ("POST", "restore") => { restore(t, store_sub, b["id"].as_str().unwrap_or(""))?; j(state(t)) }
        ("POST", "delete") => { delete(t, store_sub, b["id"].as_str().unwrap_or(""))?; j(state(t)) }
        ("POST", "config") => { set_config(&t.root, b)?; j(state(t)) }
        ("POST", "open") => { crate::api::open_folder(&t.store_dir(store_sub)); j(Ok(json!({"ok": true}))) }
        _ => Err("not found".into()),
    }
}

// ---------------------------------------------------------------- sizes

/// Total size of a folder, not following links.
pub fn dir_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else { return 0 };
    if md.is_file() { return md.len(); }
    if !md.is_dir() { return 0; }
    std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum()).unwrap_or(0)
}

// ---------------------------------------------------------------- recycle bin

/// Settings > Storage > "Keep deleted instances and servers for N days" (default 7; 0 = delete for good straight away).
pub fn trash_days() -> u64 { store::settings().get("trash_days").and_then(|v| v.as_u64()).unwrap_or(7).min(365) }

fn trash_root(kind: Kind) -> PathBuf {
    match kind { Kind::Instance => store::inst_dir().join(".trash"), Kind::Server => servers::servers_dir().join(".trash") }
}

fn remove_stores(kind: Kind, id: &str) { let _ = std::fs::remove_dir_all(stores_root(kind, id)); }

/// Deletes an instance or server: into the recycle bin when that is on, otherwise for good.
pub fn delete_target(t: &Target) -> Res {
    if t.running() { return Err(match t.kind { Kind::Instance => "Close the game before deleting this instance.".into(), Kind::Server => "Stop the server before deleting it.".into() }); }
    let _g = acquire(t)?;
    if trash_days() == 0 { purge_folder(t.kind, &t.id, &t.root); return Ok(json!({"ok": true, "trashed": false})); }
    let now = store::now() as u64;
    let key = format!("{}~{now}", t.id);
    let dest = trash_root(t.kind).join(&key);
    std::fs::create_dir_all(trash_root(t.kind)).map_err(|e| e.to_string())?;
    std::fs::rename(&t.root, &dest).map_err(|e| format!("Couldn't move it to the recycle bin: {e}"))?;
    let meta = json!({"kind": t.kind.name(), "id": t.id, "name": store::Instance::open(&dest).state["name"].as_str().filter(|_| t.kind == Kind::Instance).unwrap_or(&t.id), "deleted_at": now});
    let _ = std::fs::write(dest.join(TRASH_META), meta.to_string());
    Ok(json!({"ok": true, "trashed": true, "key": key, "kind": t.kind.name(), "days": trash_days()}))
}

/// Removes a folder for good, with the things that hang off it (playtime history, backups).
fn purge_folder(kind: Kind, id: &str, folder: &Path) {
    if kind == Kind::Instance { store::playtime_archive_from(id, folder); }
    let _ = std::fs::remove_dir_all(folder);
    remove_stores(kind, id);
}

fn kind_of(s: &str) -> Res<Kind> { match s { "instance" => Ok(Kind::Instance), "server" => Ok(Kind::Server), _ => Err("Unknown kind.".into()) } }

fn trash_item(kind: Kind, key: &str) -> Res<PathBuf> {
    if !plain_name(key) || !key.contains('~') { return Err("Unknown item.".into()); }
    let p = trash_root(kind).join(key);
    if !p.is_dir() { return Err("That item is no longer in the recycle bin.".into()); }
    Ok(p)
}

fn meta_of(kind: Kind, key: &str, p: &Path) -> Value {
    let mut m: Value = std::fs::read_to_string(p.join(TRASH_META)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    let (id, ts) = key.rsplit_once('~').unwrap_or((key, "0"));
    if m["id"].as_str().is_none() { m["id"] = json!(id); }
    if m["name"].as_str().is_none() { m["name"] = json!(id); }
    if m["deleted_at"].as_u64().is_none() { m["deleted_at"] = json!(ts.parse::<u64>().unwrap_or(0)); }
    m["kind"] = json!(kind.name());
    m
}

pub fn list_trash() -> Value {
    let days = trash_days();
    let mut items: Vec<Value> = vec![];
    for kind in [Kind::Instance, Kind::Server] {
        let Ok(rd) = std::fs::read_dir(trash_root(kind)) else { continue };
        for e in rd.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if !e.path().is_dir() || !key.contains('~') { continue; }
            let mut m = meta_of(kind, &key, &e.path());
            m["key"] = json!(key);
            m["size"] = json!(dir_size(&e.path()));
            m["expires_at"] = if days > 0 { json!(m["deleted_at"].as_u64().unwrap_or(0) + days * 86400) } else { Value::Null };
            items.push(m);
        }
    }
    items.sort_by(|a, b| b["deleted_at"].as_u64().cmp(&a["deleted_at"].as_u64()));
    json!({"items": items, "days": days})
}

pub fn restore_trash(kind: &str, key: &str) -> Res {
    let kind = kind_of(kind)?;
    let p = trash_item(kind, key)?;
    let m = meta_of(kind, key, &p);
    let id = m["id"].as_str().unwrap_or("").to_string();
    let base = match kind { Kind::Instance => store::inst_dir(), Kind::Server => servers::servers_dir() };
    let mut dest = base.join(&id);
    let mut n = 1;
    while dest.exists() || (kind == Kind::Instance && !store::valid_id(&id)) {
        if kind == Kind::Instance && !store::valid_id(&id) { return Err("That item can't be restored (its id is not valid).".into()); }
        dest = base.join(match kind { Kind::Instance => format!("{id}-r{n}"), Kind::Server => format!("{id} (restored{})", if n > 1 { format!(" {n}") } else { String::new() }) });
        n += 1;
    }
    std::fs::rename(&p, &dest).map_err(|e| format!("Couldn't restore it: {e}"))?;
    let _ = std::fs::remove_file(dest.join(TRASH_META));
    Ok(json!({"ok": true, "kind": kind.name(), "id": dest.file_name().unwrap().to_string_lossy()}))
}

pub fn delete_trash(kind: &str, key: &str) -> Res {
    let kind = kind_of(kind)?;
    let p = trash_item(kind, key)?;
    let id = meta_of(kind, key, &p)["id"].as_str().unwrap_or("").to_string();
    purge_folder(kind, &id, &p);
    Ok(json!({"ok": true}))
}

pub fn empty_trash() -> Value {
    let mut n = 0;
    for kind in [Kind::Instance, Kind::Server] {
        let Ok(rd) = std::fs::read_dir(trash_root(kind)) else { continue };
        for e in rd.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && key.contains('~') && delete_trash(kind.name(), &key).is_ok() { n += 1; }
        }
    }
    json!({"removed": n})
}

/// Removes what has been in the recycle bin longer than `trash_days`. Run at start-up and then hourly.
pub fn purge_expired() {
    let days = trash_days();
    if days == 0 { return; }
    let now = store::now() as u64;
    for kind in [Kind::Instance, Kind::Server] {
        let Ok(rd) = std::fs::read_dir(trash_root(kind)) else { continue };
        for e in rd.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if !e.path().is_dir() || !key.contains('~') { continue; }
            if now.saturating_sub(meta_of(kind, &key, &e.path())["deleted_at"].as_u64().unwrap_or(now)) >= days * 86400 { let _ = delete_trash(kind.name(), &key); }
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> (std::sync::MutexGuard<'static, ()>, PathBuf) {
        let guard = store::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("orbit-safety-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("HOME", &tmp); std::env::set_var("USERPROFILE", &tmp); std::env::set_var("APPDATA", &tmp);
        (guard, tmp)
    }

    fn mk_instance(id: &str) -> PathBuf {
        let root = store::inst_dir().join(id);
        std::fs::create_dir_all(root.join("saves/Alpha/region")).unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::write(root.join(store::STATE_NAME), r#"{"name":"Demo","config":{"mc":"1.20.1","loader":"fabric"},"mods":{"a":{"filename":"a-1.jar"}}}"#).unwrap();
        std::fs::write(root.join("saves/Alpha/level.dat"), b"level-v1").unwrap();
        std::fs::write(root.join("saves/Alpha/region/r.0.0.mca"), b"chunks-v1").unwrap();
        std::fs::write(root.join("saves/Alpha/session.lock"), b"x").unwrap();
        std::fs::write(root.join("mods/a-1.jar"), b"jar-v1").unwrap();
        root
    }

    #[test]
    fn world_backup_restore_and_prune() {
        let (_env, tmp) = scratch("world");
        let root = mk_instance("demo-0001");
        let t = Target::instance("demo-0001").unwrap();
        set_config(&root, &json!({"keep": 2})).unwrap();
        backup_worlds(&t, "manual", None).unwrap();
        let first = list(&t, "worlds")[0]["id"].as_str().unwrap().to_string();
        assert_eq!(list(&t, "worlds")[0]["worlds"][0], "Alpha");
        // change the world, then restore the backup
        std::fs::write(root.join("saves/Alpha/level.dat"), b"level-v2").unwrap();
        std::fs::write(root.join("saves/Alpha/extra.txt"), b"new").unwrap();
        restore(&t, "worlds", &first).unwrap();
        assert_eq!(std::fs::read(root.join("saves/Alpha/level.dat")).unwrap(), b"level-v1");
        assert!(!root.join("saves/Alpha/extra.txt").exists(), "files added after the backup are gone");
        assert!(!root.join("saves/Alpha/session.lock").exists(), "session.lock is never backed up");
        let l = list(&t, "worlds");
        assert!(l.iter().any(|b| b["reason"] == "pre-restore"), "restore keeps a safety copy");
        // a restore that finds the safety copy can bring the v2 state back
        let pre = l.iter().find(|b| b["reason"] == "pre-restore").unwrap()["id"].as_str().unwrap().to_string();
        restore(&t, "worlds", &pre).unwrap();
        assert_eq!(std::fs::read(root.join("saves/Alpha/level.dat")).unwrap(), b"level-v2");
        // retention: never more than `keep`
        for _ in 0..4 { backup_worlds(&t, "manual", None).unwrap(); }
        assert!(list(&t, "worlds").len() <= 2);
        assert!(!root.join(".orbit-restore-").exists());
        assert!(std::fs::read_dir(&root).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".orbit-restore")), "staging folder cleaned up");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn snapshot_undo_restores_mods_and_state() {
        let (_env, tmp) = scratch("snap");
        let root = mk_instance("demo-0002");
        let t = Target::instance("demo-0002").unwrap();
        snapshot(&t, "pre-update", false).unwrap();
        // "update all": new jar, old jar gone, state rewritten
        std::fs::remove_file(root.join("mods/a-1.jar")).unwrap();
        std::fs::write(root.join("mods/a-2.jar"), b"jar-v2").unwrap();
        std::fs::write(root.join(store::STATE_NAME), r#"{"name":"Demo","config":{"mc":"1.20.1","loader":"fabric"},"mods":{"a":{"filename":"a-2.jar"}}}"#).unwrap();
        let id = list(&t, "snapshots")[0]["id"].as_str().unwrap().to_string();
        restore(&t, "snapshots", &id).unwrap();
        assert!(root.join("mods/a-1.jar").is_file() && !root.join("mods/a-2.jar").exists());
        assert!(std::fs::read_to_string(root.join(store::STATE_NAME)).unwrap().contains("a-1.jar"));
        assert!(root.join("saves/Alpha/level.dat").is_file(), "worlds untouched by a mods-only snapshot");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bad_ids_and_hostile_zips_are_refused() {
        let (_env, tmp) = scratch("bad");
        let root = mk_instance("demo-0003");
        let t = Target::instance("demo-0003").unwrap();
        for bad in ["../x.zip", "a/b.zip", "x", "..zip", ""] { assert!(restore(&t, "worlds", bad).is_err(), "{bad}"); assert!(delete(&t, "worlds", bad).is_err()); }
        // a hand-made zip that claims to replace 'mods' inside the worlds store is still limited to what the manifest allows
        let dir = t.store_dir("worlds"); std::fs::create_dir_all(&dir).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(dir.join("1_manual.zip")).unwrap());
        z.start_file(MANIFEST, opts()).unwrap(); z.write_all(br#"{"v":1,"worlds":["../../etc"],"file_dirs":[],"state":[]}"#).unwrap(); z.finish().unwrap();
        assert!(restore(&t, "worlds", "1_manual.zip").is_err());
        let mut z = zip::ZipWriter::new(std::fs::File::create(dir.join("2_manual.zip")).unwrap());
        z.start_file(MANIFEST, opts()).unwrap(); z.write_all(br#"{"v":1,"worlds":["saves/Alpha"],"file_dirs":[],"state":[]}"#).unwrap();
        z.start_file("saves/Alpha/../../escape.txt", opts()).unwrap(); z.write_all(b"x").unwrap(); z.finish().unwrap();
        let _ = restore(&t, "worlds", "2_manual.zip");
        assert!(!root.join("escape.txt").exists() && !store::inst_dir().join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recycle_bin_round_trip_and_expiry() {
        let (_env, tmp) = scratch("trash");
        let root = mk_instance("demo-0004");
        let t = Target::instance("demo-0004").unwrap();
        let r = delete_target(&t).unwrap();
        assert_eq!(r["trashed"], true);
        assert!(!root.exists());
        assert!(store::instance_folders(&store::inst_dir()).is_empty(), "a trashed instance is not listed");
        let l = list_trash();
        assert_eq!(l["items"].as_array().unwrap().len(), 1);
        assert_eq!(l["items"][0]["name"], "Demo");
        let key = l["items"][0]["key"].as_str().unwrap().to_string();
        restore_trash("instance", &key).unwrap();
        assert!(root.join("saves/Alpha/level.dat").is_file());
        assert!(!root.join(TRASH_META).exists());
        // expiry: an old enough item is removed by the purge, a recent one is kept
        let t = Target::instance("demo-0004").unwrap();
        delete_target(&t).unwrap();
        purge_expired();
        assert_eq!(list_trash()["items"].as_array().unwrap().len(), 1, "fresh items stay");
        let key = list_trash()["items"][0]["key"].as_str().unwrap().to_string();
        let p = trash_root(Kind::Instance).join(&key);
        std::fs::write(p.join(TRASH_META), json!({"kind":"instance","id":"demo-0004","name":"Demo","deleted_at": 1000}).to_string()).unwrap();
        purge_expired();
        assert_eq!(list_trash()["items"].as_array().unwrap().len(), 0, "old items are purged");
        assert!(delete_trash("instance", "../escape~1").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn deleting_with_the_bin_off_is_permanent() {
        let (_env, tmp) = scratch("perm");
        let root = mk_instance("demo-0005");
        let mut st = store::settings(); st.insert("trash_days".into(), json!(0)); store::save_settings(&st).unwrap();
        let t = Target::instance("demo-0005").unwrap();
        backup_worlds(&t, "manual", None).unwrap();
        assert_eq!(delete_target(&t).unwrap()["trashed"], false);
        assert!(!root.exists() && list_trash()["items"].as_array().unwrap().is_empty());
        assert!(!stores_root(Kind::Instance, "demo-0005").exists(), "its backups go with it");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
