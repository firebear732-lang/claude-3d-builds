//! Live 3D model viewer window (minifb + software renderer).

use crate::materials::process_names;
use crate::project::{
    current_version, load_meshes, load_state, version_dir, version_meta, BUILD_FILE,
    MODEL_FILE, OUT_DIR,
};
use crate::render::{
    render_view, render_view_dir, view_names, Camera, Image, RenderOpts, RenderPart, Section,
    BACKGROUND, INK, MUTED,
};
use crate::util::{ctx, err, fmt, fmt_size, now_iso, read_json, ProjectError, Result};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::rc::Rc;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

pub const STATE_NAME: &str = "viewer.json";
pub const LOCK_NAME: &str = "viewer.lock";
pub const DEFAULT_VIEW: &str = "iso";
pub const POLL_MS: u64 = 450;

static LOCK_GUARD: Mutex<()> = Mutex::new(());

fn state_path(project: &Path) -> PathBuf {
    project.join(OUT_DIR).join(STATE_NAME)
}

fn lock_path(project: &Path) -> PathBuf {
    project.join(OUT_DIR).join(LOCK_NAME)
}

pub fn read_viewer_state(project: &Path) -> Value {
    read_json(&state_path(project), Some(Value::Object(Map::new()))).unwrap_or(Value::Object(Map::new()))
}

pub fn write_viewer_state(project: &Path, state: &Value) -> Result<()> {
    let p = state_path(project);
    if let Some(parent) = p.parent() {
        ctx(fs::create_dir_all(parent), "Cannot create viewer folder")?;
    }
    let tmp = p.with_file_name(format!(
        "{}.{}.tmp",
        p.file_name().and_then(|s| s.to_str()).unwrap_or(STATE_NAME),
        std::process::id()
    ));
    let mut text = serde_json::to_string_pretty(state).unwrap_or_else(|_| "{}".into());
    text.push('\n');
    ctx(fs::write(&tmp, text), "Cannot write viewer state")?;
    ctx(fs::rename(&tmp, &p), "Cannot write viewer state")
}

// --------------------------------------------------------------------------- process / display checks
pub fn viewer_disabled() -> bool {
    match std::env::var("CLAUDE3D_NO_VIEWER") {
        Ok(v) => matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => false,
    }
}

pub fn has_display() -> bool {
    if cfg!(target_os = "windows") || cfg!(target_os = "macos") {
        return true;
    }
    std::env::var("DISPLAY").map(|v| !v.is_empty()).unwrap_or(false)
}

#[cfg(unix)]
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    // kill(pid, 0)
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let e = std::io::Error::last_os_error();
    matches!(e.raw_os_error(), Some(libc::EPERM))
}

#[cfg(windows)]
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    #[allow(non_snake_case)]
    mod ffi {
        extern "system" {
            pub fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut core::ffi::c_void;
            pub fn GetExitCodeProcess(hProcess: *mut core::ffi::c_void, lpExitCode: *mut u32) -> i32;
            pub fn CloseHandle(hObject: *mut core::ffi::c_void) -> i32;
        }
    }
    unsafe {
        let h = ffi::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = ffi::GetExitCodeProcess(h, std::ptr::addr_of_mut!(code));
        ffi::CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE
    }
}

fn acquire_lock(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let fh = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .ok()?;
    #[cfg(unix)]
    {
        let rc = unsafe { libc::flock(fh.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return None;
        }
    }
    // shortcut: no flock on Windows, single-viewer dedupe relies on pid_alive in viewer.json,
    // upgrade to LockFileEx if duplicate windows ever appear
    Some(fh)
}

fn release_lock(fh: File) {
    #[cfg(unix)]
    unsafe {
        libc::flock(fh.as_raw_fd(), libc::LOCK_UN);
    }
    drop(fh);
}

pub fn lock_is_held(project: &Path) -> bool {
    let p = lock_path(project);
    if !p.exists() {
        return false;
    }
    let _g = LOCK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    match acquire_lock(&p) {
        None => true,
        Some(fh) => {
            release_lock(fh);
            false
        }
    }
}

// --------------------------------------------------------------------------- auto-launch
pub fn viewer_command(project: &Path, view: Option<&str>, wireframe: Option<bool>, grid: Option<bool>) -> Vec<String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "claude3d".into());
    let root = crate::project::abs_path(project);
    let mut cmd = vec![
        exe,
        "viewer".to_string(),
        "-C".to_string(),
        root.to_string_lossy().into_owned(),
    ];
    if let Some(v) = view {
        cmd.push("--view".into());
        cmd.push(v.to_string());
    }
    if wireframe == Some(true) {
        cmd.push("--wireframe".into());
    }
    if grid == Some(true) {
        cmd.push("--grid".into());
    }
    cmd
}

pub fn ensure_viewer(
    project: &Path,
    view: Option<&str>,
    wireframe: Option<bool>,
    grid: Option<bool>,
) -> Value {
    let mut out = Map::new();
    let root = crate::project::abs_path(project);
    if viewer_disabled() {
        out.insert("status".into(), Value::String("disabled".into()));
        return Value::Object(out);
    }
    if !has_display() {
        out.insert("status".into(), Value::String("no-display".into()));
        return Value::Object(out);
    }
    if !root.is_dir() {
        out.insert("status".into(), Value::String("no-project".into()));
        return Value::Object(out);
    }
    let state = read_viewer_state(&root);
    let pid = state.get("pid").and_then(|v| v.as_i64()).unwrap_or(0);
    if pid > 0 && pid_alive(pid) {
        out.insert("status".into(), Value::String("running".into()));
        out.insert("pid".into(), Value::from(pid));
        return Value::Object(out);
    }
    if lock_is_held(&root) {
        out.insert("status".into(), Value::String("running".into()));
        if pid > 0 {
            out.insert("pid".into(), Value::from(pid));
        } else {
            out.insert("pid".into(), Value::Null);
        }
        return Value::Object(out);
    }
    let cmd = viewer_command(&root, view, wireframe, grid);
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(&root);
    #[cfg(unix)]
    command.process_group(0);
    match command.spawn() {
        Ok(child) => {
            let child_pid = child.id() as i64;
            let mut st = state.as_object().cloned().unwrap_or_default();
            st.insert("pid".into(), Value::from(child_pid));
            st.insert("project".into(), Value::String(root.to_string_lossy().into_owned()));
            st.insert("started".into(), Value::String(now_iso()));
            let _ = write_viewer_state(&root, &Value::Object(st));
            out.insert("status".into(), Value::String("started".into()));
            out.insert("pid".into(), Value::from(child_pid));
            Value::Object(out)
        }
        Err(exc) => {
            out.insert("status".into(), Value::String("failed".into()));
            out.insert("error".into(), Value::String(exc.to_string()));
            Value::Object(out)
        }
    }
}

// --------------------------------------------------------------------------- geometry helpers
pub fn direction_to_angles(direction: &[f64; 3]) -> Result<(f64, f64)> {
    let n = (direction[0] * direction[0] + direction[1] * direction[1] + direction[2] * direction[2]).sqrt();
    if n < 1e-12 {
        return err("View direction has zero length.");
    }
    let x = direction[0] / n;
    let y = direction[1] / n;
    let z = (direction[2] / n).clamp(-1.0, 1.0);
    Ok((y.atan2(x), z.asin()))
}

pub fn angles_to_direction(azimuth: f64, elevation: f64) -> [f64; 3] {
    let ce = elevation.cos();
    [ce * azimuth.cos(), ce * azimuth.sin(), elevation.sin()]
}

/// Validate a saved window geometry string such as "960x700+10+20".
pub fn clean_geometry(text: &str) -> Option<String> {
    let t = text.trim();
    let bytes = t.as_bytes();
    let mut i = 0;
    let read_uint = |i: &mut usize| -> Option<u64> {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        if *i == start {
            return None;
        }
        std::str::from_utf8(&bytes[start..*i]).ok()?.parse::<u64>().ok()
    };
    let w = read_uint(&mut i)?;
    if i >= bytes.len() || bytes[i] != b'x' {
        return None;
    }
    i += 1;
    let h = read_uint(&mut i)?;
    if !(320..=10000).contains(&w) || !(240..=10000).contains(&h) {
        return None;
    }
    if i == bytes.len() {
        return Some(format!("{w}x{h}"));
    }
    // Parse optional +X+Y / -X-Y offsets.
    let rest = &t[i..];
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0;
    for (idx, ch) in rest.char_indices() {
        if (ch == '+' || ch == '-') && idx > start {
            parts.push(&rest[start..idx]);
            start = idx;
        }
    }
    parts.push(&rest[start..]);
    if parts.len() == 2 {
        let px = parts[0].parse::<i64>().ok();
        let py = parts[1].parse::<i64>().ok();
        if let (Some(x), Some(y)) = (px, py) {
            if x < -(w as i64) + 80 || y < -40 || x > 12000 || y > 12000 {
                return Some(format!("{w}x{h}"));
            }
            let (px, py) = (parts[0], parts[1]);
            return Some(format!("{w}x{h}{px}{py}"));
        }
    }
    Some(format!("{w}x{h}"))
}

fn stat_mtime_ns(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn fingerprint(root: &Path) -> (i64, i64, i64) {
    (
        stat_mtime_ns(&root.join(BUILD_FILE)),
        stat_mtime_ns(&root.join(MODEL_FILE)),
        stat_mtime_ns(&root.join("versions")),
    )
}

fn model_changed(root: &Path, version: i64) -> bool {
    let model_m = stat_mtime_ns(&root.join(MODEL_FILE));
    if model_m == 0 {
        return false;
    }
    let meta_m = stat_mtime_ns(&version_dir(root, version).join("meta.json"));
    if meta_m == 0 {
        return false;
    }
    model_m > meta_m + 1_000_000
}

// --------------------------------------------------------------------------- placeholder
fn placeholder_image(width: usize, height: usize, title: &str, message: &str) -> Image {
    let mut img = Image::new(width, height, BACKGROUND);
    let cx = width as f64 / 2.0;
    let cy = height as f64 / 2.0 - height as f64 * 0.07;
    let r = 22.0f64.max(width.min(height) as f64 * 0.11);
    let corner = |sx: f64, sy: f64, sz: f64| -> (f64, f64) {
        let u = (sx - sy) * 0.866;
        let v = (sx + sy) * 0.5 - sz;
        (cx + u * r, cy + v * r * 0.82)
    };
    let line_c = [196u8, 204, 216];
    for sx in [-1.0f64, 1.0] {
        for sy in [-1.0f64, 1.0] {
            for sz in [-1.0f64, 1.0] {
                for axis in 0..3 {
                    let vals = [sx, sy, sz];
                    if vals[axis] < 0.0 {
                        let a = corner(sx, sy, sz);
                        let mut bv = vals;
                        bv[axis] = 1.0;
                        let b = corner(bv[0], bv[1], bv[2]);
                        img.line(a.0, a.1, b.0, b.1, line_c, 2, 255);
                    }
                }
            }
        }
    }
    let ts = (width / 28).clamp(15, 28) as u32;
    let ms = (width / 52).clamp(10, 15) as u32;
    let ty = (cy + r * 1.75) as i32;
    let tw = crate::render::text_width(title, ts);
    img.text(((cx as i32) - tw / 2).max(8), ty, title, ts, INK);
    let msg = if message.chars().count() > 110 {
        format!("{}...", message.chars().take(107).collect::<String>())
    } else {
        message.to_string()
    };
    let tw2 = crate::render::text_width(&msg, ms);
    let step = 28i32.max((width / 30) as i32);
    img.text(((cx as i32) - tw2 / 2).max(8), ty + step, &msg, ms, MUTED);
    img
}

// --------------------------------------------------------------------------- frame rendering

struct CachedScene {
    parts: Vec<RenderPart>,
    totals: Value,
}

thread_local! {
    static SCENE_CACHE: RefCell<HashMap<(PathBuf, i64, i64), Rc<CachedScene>>> =
        RefCell::new(HashMap::new());
}

fn get_scene(root: &Path, v: i64) -> Result<Rc<CachedScene>> {
    let stamp = stat_mtime_ns(&version_dir(root, v).join("meta.json"));
    let key = (root.to_path_buf(), v, stamp);
    if let Some(hit) = SCENE_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(hit);
    }
    let loaded = load_meshes(root, Some(v))?;
    let meta = version_meta(root, v)?;
    let totals = meta.get("totals").cloned().unwrap_or(Value::Object(Map::new()));
    let parts: Vec<RenderPart> = loaded.iter().map(RenderPart::from_loaded).collect();
    let scene = Rc::new(CachedScene { parts, totals });
    SCENE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() > 6 {
            cache.clear();
        }
        cache.insert(key, scene.clone());
    });
    Ok(scene)
}

#[derive(Clone)]
pub struct LiveOpts {
    pub wireframe: bool,
    pub grid: bool,
    pub zoom: f64,
    pub supersample: usize,
    pub direction: Option<[f64; 3]>,
    pub section: Option<Section>,
    pub explode: f64,
    pub compare: Option<i64>,
}

impl Default for LiveOpts {
    fn default() -> Self {
        LiveOpts {
            wireframe: false,
            grid: false,
            zoom: 1.0,
            supersample: 2,
            direction: None,
            section: None,
            explode: 0.0,
            compare: None,
        }
    }
}

fn zoom_bounds(parts: &[RenderPart], zoom: f64) -> Option<(crate::mesh::V3, crate::mesh::V3)> {
    let z = zoom.clamp(0.2, 8.0);
    if (z - 1.0).abs() <= 1e-3 || parts.is_empty() {
        return None;
    }
    let mut mn = [f64::INFINITY; 3];
    let mut mx = [f64::NEG_INFINITY; 3];
    for p in parts {
        let (a, b) = p.mesh.bounds();
        for (i, val) in [a.x, a.y, a.z].iter().enumerate() {
            mn[i] = mn[i].min(*val);
        }
        for (i, val) in [b.x, b.y, b.z].iter().enumerate() {
            mx[i] = mx[i].max(*val);
        }
    }
    let center = [
        (mn[0] + mx[0]) / 2.0,
        (mn[1] + mx[1]) / 2.0,
        (mn[2] + mx[2]) / 2.0,
    ];
    let half = [
        (mx[0] - mn[0]) / 2.0 / z,
        (mx[1] - mn[1]) / 2.0 / z,
        (mx[2] - mn[2]) / 2.0 / z,
    ];
    Some((
        crate::mesh::V3::new(center[0] - half[0], center[1] - half[1], center[2] - half[2]),
        crate::mesh::V3::new(center[0] + half[0], center[1] + half[1], center[2] + half[2]),
    ))
}

fn tint_parts(parts: &[RenderPart], color: &str) -> Vec<RenderPart> {
    parts
        .iter()
        .map(|p| RenderPart {
            name: p.name.clone(),
            color: color.to_string(),
            mesh: p.mesh.clone(),
            face_colors: None,
            explode_dir: p.explode_dir,
        })
        .collect()
}

pub fn render_live_scene(
    project: &Path,
    width: usize,
    height: usize,
    view: &str,
    live: &LiveOpts,
) -> Result<(Image, Value)> {
    let root = crate::project::abs_path(project);
    let w = width.max(64);
    let h = height.max(64);
    let state = load_state(&root)?;
    let name = state
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("model")
                .to_string()
        });
    let v = current_version(&state);
    let mut info = Map::new();
    info.insert("name".into(), Value::String(name.clone()));
    if v < 1 {
        let img = placeholder_image(w, h, &name, "No build yet. Run: claude3d build");
        info.insert("version".into(), Value::from(0));
        info.insert("parts".into(), Value::from(0));
        info.insert("model_changed".into(), Value::Bool(false));
        return Ok((img, Value::Object(info)));
    }
    let scene = get_scene(&root, v)?;
    let mut old_scene: Option<Rc<CachedScene>> = None;
    let mut old_v = None;
    if let Some(cmp) = live.compare {
        if cmp >= 1 && cmp != v {
            if let Ok(sc) = get_scene(&root, cmp) {
                if !sc.parts.is_empty() {
                    old_scene = Some(sc);
                    old_v = Some(cmp);
                }
            }
        }
    }
    let combined: Option<Vec<RenderPart>> = old_scene.as_ref().map(|old| {
        let mut all = tint_parts(&old.parts, "#e5484d");
        all.extend(tint_parts(&scene.parts, "#2f9e44"));
        all
    });
    let used: &[RenderPart] = match &combined {
        Some(all) => all.as_slice(),
        None => scene.parts.as_slice(),
    };
    let bounds = zoom_bounds(used, live.zoom);
    let mut opts = RenderOpts::default();
    opts.grid = live.grid;
    opts.wireframe = live.wireframe;
    opts.supersample = live.supersample.max(1);
    opts.bounds = bounds;
    opts.section = live.section.clone();
    opts.explode = live.explode;
    let img = match live.direction {
        Some(d) => render_view_dir(used, d, w, h, &opts)?,
        None => render_view(used, view, w, h, &opts)?,
    };
    info.insert("version".into(), Value::from(v));
    info.insert("parts".into(), Value::from(scene.parts.len() as i64));
    info.insert(
        "bbox_mm".into(),
        scene.totals.get("bbox_mm").cloned().unwrap_or(Value::Null),
    );
    info.insert(
        "mass_g".into(),
        scene.totals.get("mass_g").cloned().unwrap_or(Value::Null),
    );
    info.insert(
        "material".into(),
        state.get("material").cloned().unwrap_or(Value::Null),
    );
    info.insert(
        "process".into(),
        state.get("process").cloned().unwrap_or(Value::Null),
    );
    info.insert(
        "model_changed".into(),
        Value::Bool(model_changed(&root, v)),
    );
    info.insert(
        "section".into(),
        Value::Bool(live.section.is_some()),
    );
    if let Some(s) = &live.section {
        info.insert(
            "section_axis".into(),
            Value::String(["x", "y", "z"][s.axis.min(2)].to_string()),
        );
        info.insert("section_offset".into(), Value::from((s.offset * 100.0).round() / 100.0));
    }
    info.insert("explode".into(), Value::from(live.explode));
    info.insert(
        "compare".into(),
        match old_v {
            Some(x) => Value::from(x),
            None => Value::Null,
        },
    );
    Ok((img, Value::Object(info)))
}

fn pick_at(
    root: &Path,
    w: usize,
    h: usize,
    view: &str,
    live: &LiveOpts,
    px: f64,
    py: f64,
) -> Option<String> {
    let state = load_state(root).ok()?;
    let v = current_version(&state);
    if v < 1 {
        return None;
    }
    let scene = get_scene(root, v).ok()?;
    let old_scene = live.compare.and_then(|cmp| {
        if cmp >= 1 && cmp != v {
            get_scene(root, cmp).ok()
        } else {
            None
        }
    });
    let combined: Option<Vec<RenderPart>> = old_scene.as_ref().map(|old| {
        let mut all = tint_parts(&old.parts, "#e5484d");
        all.extend(tint_parts(&scene.parts, "#2f9e44"));
        all
    });
    let used: &[RenderPart] = match &combined {
        Some(all) => all.as_slice(),
        None => scene.parts.as_slice(),
    };
    let mut opts = RenderOpts::default();
    opts.bounds = zoom_bounds(used, live.zoom);
    opts.section = live.section.clone();
    opts.explode = live.explode;
    crate::render::part_at(used, view, live.direction, w, h, &opts, px, py)
}

#[allow(clippy::too_many_arguments)]
pub fn render_live_frame(
    project: &Path,
    width: usize,
    height: usize,
    view: &str,
    wireframe: bool,
    grid: bool,
    zoom: f64,
    supersample: usize,
    direction: Option<[f64; 3]>,
) -> Result<(Image, Value)> {
    let live = LiveOpts {
        wireframe,
        grid,
        zoom,
        supersample,
        direction,
        ..LiveOpts::default()
    };
    render_live_scene(project, width, height, view, &live)
}

fn draw_chrome(img: &mut Image, info: &Value, root: &Path) {
    let w = img.w;
    let h = img.h;
    let name = info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| root.file_name().and_then(|s| s.to_str()).unwrap_or("model"));
    let v = info.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
    let mut bits: Vec<String> = vec![name.to_string(), format!("v{v}")];
    if let Some(bbox) = info.get("bbox_mm").and_then(|v| v.as_array()) {
        let b: Vec<f64> = bbox.iter().filter_map(|x| x.as_f64()).collect();
        if b.len() == 3 {
            bits.push(format!("{} mm", fmt_size(&b)));
        }
    }
    if let Some(mass) = info.get("mass_g").and_then(|v| v.as_f64()) {
        bits.push(format!("{} g", fmt(mass, 1)));
    }
    if let Some(mat) = info.get("material").and_then(|v| v.as_str()) {
        bits.push(mat.to_string());
    }
    if let Some(parts) = info.get("parts").and_then(|v| v.as_i64()) {
        if parts > 1 {
            bits.push(format!("{parts} parts"));
        }
    }
    if info.get("section").and_then(|v| v.as_bool()) == Some(true) {
        let axis = info.get("section_axis").and_then(|v| v.as_str()).unwrap_or("z");
        let off = info.get("section_offset").and_then(|v| v.as_f64()).unwrap_or(0.0);
        bits.push(format!("section {axis}={off:.1}"));
    }
    if let Some(e) = info.get("explode").and_then(|v| v.as_f64()) {
        if e > 0.0 {
            bits.push(format!("explode {e:.2}"));
        }
    }
    if let Some(c) = info.get("compare").and_then(|v| v.as_i64()) {
        let cur = info.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
        bits.push(format!("compare v{c} (red) vs v{cur} (green)"));
    }
    if let Some(picked) = info.get("picked").and_then(|v| v.as_str()) {
        bits.push(format!("part: {picked}"));
    }
    if info.get("model_changed").and_then(|v| v.as_bool()) == Some(true) {
        bits.push("model.rhai changed, run claude3d build".into());
    }
    let top = h as i32 - 38;
    img.fill_rect(0, top, w as i32, h as i32, [255, 255, 255]);
    img.text(10, top + 4, &bits.join("  \u{00b7}  "), 12, MUTED);
    img.text(
        10,
        top + 20,
        "X section  Z axis  [ ] offset  E explode  C compare  click part  W wireframe  G grid  1-4 views  R reset",
        11,
        MUTED,
    );
}

fn window_title(info: &Value, root: &Path) -> String {
    let name = info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| root.file_name().and_then(|s| s.to_str()).unwrap_or("model"));
    let v = info.get("version").and_then(|v| v.as_i64()).unwrap_or(0);
    if v < 1 {
        format!("claude3d viewer - {name}")
    } else {
        format!("claude3d viewer - {name} - v{v}")
    }
}

// --------------------------------------------------------------------------- window loop
fn hex(rgb: [u8; 3]) -> u32 {
    ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | rgb[2] as u32
}

pub fn run_viewer(
    project: &Path,
    view: Option<&str>,
    wireframe: Option<bool>,
    grid: Option<bool>,
) -> Result<i32> {
    let root = crate::project::abs_path(project);
    if !root.is_dir() {
        return err(format!("Project folder not found: {}", root.display()));
    }
    if let Some(v) = view {
        if !view_names().contains(&v) {
            return err(format!(
                "Unknown view {v:?}. Choose one of: {}.",
                view_names().join(", ")
            ));
        }
    }
    let lock = {
        let _g = LOCK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        acquire_lock(&lock_path(&root))
    };
    let Some(lock) = lock else {
        return Ok(0); // Another viewer window is already open for this project.
    };
    let result = run_viewer_inner(&root, view, wireframe, grid);
    let _g = LOCK_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    release_lock(lock);
    result
}

fn saved_f64(state: &Value, key: &str, default: f64) -> f64 {
    state.get(key).and_then(|v| v.as_f64()).unwrap_or(default)
}

fn section_range(root: &Path, axis: usize) -> (f64, f64) {
    let state = load_state(root).ok();
    let v = state.as_ref().map(current_version).unwrap_or(0);
    if v >= 1 {
        if let Ok(meta) = version_meta(root, v) {
            if let Some(t) = meta.get("totals") {
                let lo = t
                    .get("bbox_min")
                    .and_then(|a| a.get(axis))
                    .and_then(|x| x.as_f64());
                let hi = t
                    .get("bbox_max")
                    .and_then(|a| a.get(axis))
                    .and_then(|x| x.as_f64());
                if let (Some(a), Some(b)) = (lo, hi) {
                    if b > a {
                        return (a, b);
                    }
                }
            }
        }
    }
    (0.0, 10.0)
}

fn previous_version(root: &Path) -> Option<i64> {
    let state = load_state(root).ok()?;
    let v = current_version(&state);
    if v > 1 {
        Some(v - 1)
    } else {
        None
    }
}

fn axis_label(axis: usize) -> &'static str {
    match axis {
        0 => "x",
        1 => "y",
        _ => "z",
    }
}

#[allow(clippy::too_many_arguments)]
fn write_live_state(
    root: &Path,
    pid: i64,
    w: usize,
    h: usize,
    view_name: &str,
    az: f64,
    el: f64,
    zoom: f64,
    wire: bool,
    grid: bool,
    section_on: bool,
    section_axis: usize,
    section_offset: f64,
    explode: f64,
    compare: bool,
) {
    let mut st = read_viewer_state(root).as_object().cloned().unwrap_or_default();
    st.insert("pid".into(), Value::from(pid));
    st.insert("project".into(), Value::String(root.to_string_lossy().into_owned()));
    st.insert("geometry".into(), Value::String(format!("{w}x{h}")));
    st.insert("view".into(), Value::String(view_name.to_string()));
    st.insert("azimuth".into(), Value::from((az * 1e5).round() / 1e5));
    st.insert("elevation".into(), Value::from((el * 1e5).round() / 1e5));
    st.insert("wireframe".into(), Value::Bool(wire));
    st.insert("grid".into(), Value::Bool(grid));
    st.insert("zoom".into(), Value::from((zoom * 1e3).round() / 1e3));
    st.insert("section".into(), Value::Bool(section_on));
    st.insert("section_axis".into(), Value::String(axis_label(section_axis).into()));
    st.insert(
        "section_offset".into(),
        Value::from((section_offset * 100.0).round() / 100.0),
    );
    st.insert("explode".into(), Value::from((explode * 100.0).round() / 100.0));
    st.insert("compare".into(), Value::Bool(compare));
    if pid != 0 {
        st.insert("started".into(), Value::String(now_iso()));
    }
    let _ = write_viewer_state(root, &Value::Object(st));
}

fn run_viewer_inner(
    root: &Path,
    view: Option<&str>,
    wireframe: Option<bool>,
    grid: Option<bool>,
) -> Result<i32> {
    let saved = read_viewer_state(root);
    let saved_view = saved
        .get("view")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_VIEW)
        .to_string();
    let mut view_name = if let Some(v) = view {
        v.to_string()
    } else if saved_view == "custom" || view_names().contains(&saved_view.as_str()) {
        saved_view
    } else {
        DEFAULT_VIEW.to_string()
    };
    let mut custom_dir: Option<[f64; 3]> = None;
    let mut az;
    let mut el;
    if view_name == "custom" {
        az = saved_f64(&saved, "azimuth", 0.0);
        el = saved_f64(&saved, "elevation", 0.5);
        if saved.get("azimuth").and_then(|v| v.as_f64()).is_none() {
            let d = crate::render::view_dir(DEFAULT_VIEW).unwrap_or([1.0, -1.0, 0.6]);
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
        }
        el = el.clamp(-1.45, 1.45);
        custom_dir = Some(angles_to_direction(az, el));
    } else {
        let d = crate::render::view_dir(&view_name).unwrap_or([1.0, -1.0, 0.6]);
        let (a, e) = direction_to_angles(&d)?;
        az = a;
        el = e;
    }
    let mut zoom = saved_f64(&saved, "zoom", 1.0).clamp(0.35, 5.0);
    let mut wire = wireframe.unwrap_or_else(|| saved.get("wireframe").and_then(|v| v.as_bool()).unwrap_or(false));
    let mut use_grid = grid.unwrap_or_else(|| saved.get("grid").and_then(|v| v.as_bool()).unwrap_or(false));
    let mut section_on = saved.get("section").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut section_axis = match saved.get("section_axis").and_then(|v| v.as_str()) {
        Some("x") => 0,
        Some("y") => 1,
        _ => 2,
    };
    let (sec_lo0, sec_hi0) = section_range(root, section_axis);
    let mut section_offset = saved
        .get("section_offset")
        .and_then(|v| v.as_f64())
        .unwrap_or((sec_lo0 + sec_hi0) / 2.0)
        .clamp(sec_lo0, sec_hi0);
    let mut explode = saved_f64(&saved, "explode", 0.0).clamp(0.0, 3.0);
    let mut compare_on = saved.get("compare").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut selected: Option<String> = None;

    // Window size from saved geometry or defaults.
    let (mut win_w, mut win_h) = (960usize, 700usize);
    if let Some(g) = saved.get("geometry").and_then(|v| v.as_str()).and_then(clean_geometry) {
        if let Some((w, h)) = g.split_once('x') {
            let hpart: String = h.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let (Ok(wv), Ok(hv)) = (w.parse::<usize>(), hpart.parse::<usize>()) {
                win_w = wv;
                win_h = hv;
            }
        }
    }
    let mut window = minifb::Window::new(
        &format!("claude3d viewer - {}", root.file_name().and_then(|s| s.to_str()).unwrap_or("model")),
        win_w,
        win_h,
        minifb::WindowOptions {
            resize: true,
            ..Default::default()
        },
    )
    .map_err(|e| {
        ProjectError(format!(
            "Cannot open the viewer window: {e}. On a headless machine set CLAUDE3D_NO_VIEWER=1."
        ))
    })?;
    window.set_target_fps(30);

    let save_state = |pid: i64,
                      w: usize,
                      h: usize,
                      view_name: &str,
                      az: f64,
                      el: f64,
                      zoom: f64,
                      wire: bool,
                      grid: bool,
                      section_on: bool,
                      section_axis: usize,
                      section_offset: f64,
                      explode: f64,
                      compare_on: bool| {
        write_live_state(
            root,
            pid,
            w,
            h,
            view_name,
            az,
            el,
            zoom,
            wire,
            grid,
            section_on,
            section_axis,
            section_offset,
            explode,
            compare_on,
        );
    };
    save_state(
        std::process::id() as i64,
        win_w,
        win_h,
        &view_name,
        az,
        el,
        zoom,
        wire,
        use_grid,
        section_on,
        section_axis,
        section_offset,
        explode,
        compare_on,
    );

    let mut last_fp = fingerprint(root);
    let mut last_info = Value::Object(Map::new());
    let mut frame_buf: Vec<u32> = vec![0; win_w * win_h];
    let mut last_mouse: Option<(f32, f32)> = None;
    let mut press_pos: Option<(f32, f32)> = None;
    let mut dragging = false;
    let mut last_render = std::time::Instant::now();
    let mut dirty = true;

    while window.is_open() && !window.is_key_down(minifb::Key::Escape) {
        let (cw, ch) = window.get_size();
        let cw = cw.max(64);
        let ch = ch.max(64);
        if cw != win_w || ch != win_h {
            win_w = cw;
            win_h = ch;
            dirty = true;
        }
        // Poll the project for changes.
        let fp = fingerprint(root);
        if fp != last_fp {
            last_fp = fp;
            dirty = true;
        }
        // Input: drag to rotate; click to pick a part.
        let mouse = window.get_mouse_pos(minifb::MouseMode::Clamp);
        if window.get_mouse_down(minifb::MouseButton::Left) {
            if let (Some((x, y)), Some((lx, ly))) = (mouse, last_mouse) {
                if dragging {
                    az -= (x - lx) as f64 * 0.012;
                    el = (el + (y - ly) as f64 * 0.012).clamp(-1.45, 1.45);
                    view_name = "custom".to_string();
                    custom_dir = Some(angles_to_direction(az, el));
                    dirty = true;
                }
            }
            if !dragging {
                press_pos = mouse.map(|(x, y)| (x, y));
            }
            dragging = true;
        } else {
            if dragging {
                if let (Some((px, py)), Some((mx, my))) = (press_pos, mouse) {
                    let dx = mx - px;
                    let dy = my - py;
                    if dx * dx + dy * dy < 16.0 {
                        let live = LiveOpts {
                            wireframe: wire,
                            grid: use_grid,
                            zoom,
                            supersample: 2,
                            direction: if view_name == "custom" { custom_dir } else { None },
                            section: if section_on {
                                Some(Section {
                                    axis: section_axis,
                                    offset: section_offset,
                                    keep: "min".into(),
                                })
                            } else {
                                None
                            },
                            explode,
                            compare: if compare_on { previous_version(root) } else { None },
                        };
                        selected = pick_at(root, win_w, win_h, &view_name, &live, mx as f64, my as f64);
                        dirty = true;
                    }
                }
            }
            dragging = false;
            press_pos = None;
        }
        last_mouse = mouse;
        if let Some((_sx, sy)) = window.get_scroll_wheel() {
            if sy != 0.0 {
                let factor = if sy > 0.0 { 1.1 } else { 1.0 / 1.1 };
                zoom = (zoom * factor).clamp(0.35, 5.0);
                dirty = true;
            }
        }
        let pressed = |k: minifb::Key| window.is_key_pressed(k, minifb::KeyRepeat::No);
        if pressed(minifb::Key::Key1) {
            view_name = "iso".into();
            custom_dir = None;
            zoom = 1.0;
            let d = crate::render::view_dir("iso").unwrap();
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
            dirty = true;
        }
        if pressed(minifb::Key::Key2) {
            view_name = "front".into();
            custom_dir = None;
            zoom = 1.0;
            let d = crate::render::view_dir("front").unwrap();
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
            dirty = true;
        }
        if pressed(minifb::Key::Key3) {
            view_name = "right".into();
            custom_dir = None;
            zoom = 1.0;
            let d = crate::render::view_dir("right").unwrap();
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
            dirty = true;
        }
        if pressed(minifb::Key::Key4) {
            view_name = "top".into();
            custom_dir = None;
            zoom = 1.0;
            let d = crate::render::view_dir("top").unwrap();
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
            dirty = true;
        }
        if pressed(minifb::Key::G) {
            use_grid = !use_grid;
            dirty = true;
        }
        if pressed(minifb::Key::W) {
            wire = !wire;
            dirty = true;
        }
        if pressed(minifb::Key::X) {
            section_on = !section_on;
            if section_on {
                let (lo, hi) = section_range(root, section_axis);
                section_offset = (lo + hi) / 2.0;
            }
            dirty = true;
        }
        if pressed(minifb::Key::Z) {
            section_axis = (section_axis + 1) % 3;
            let (lo, hi) = section_range(root, section_axis);
            section_offset = (lo + hi) / 2.0;
            if section_on {
                dirty = true;
            }
        }
        if pressed(minifb::Key::LeftBracket) || pressed(minifb::Key::RightBracket) {
            section_on = true;
            let (lo, hi) = section_range(root, section_axis);
            let step = ((hi - lo) / 20.0).max(0.5);
            if pressed(minifb::Key::LeftBracket) {
                section_offset = (section_offset - step).clamp(lo, hi);
            } else {
                section_offset = (section_offset + step).clamp(lo, hi);
            }
            dirty = true;
        }
        if pressed(minifb::Key::E) {
            explode = if explode > 0.0 { 0.0 } else { 1.0 };
            dirty = true;
        }
        if pressed(minifb::Key::C) {
            if previous_version(root).is_some() {
                compare_on = !compare_on;
                dirty = true;
            }
        }
        if pressed(minifb::Key::R) {
            view_name = "iso".into();
            custom_dir = None;
            zoom = 1.0;
            let d = crate::render::view_dir("iso").unwrap();
            let (a, e) = direction_to_angles(&d)?;
            az = a;
            el = e;
            dirty = true;
        }
        if dirty && last_render.elapsed() >= Duration::from_millis(25) {
            let ss = if win_w * win_h > 1_600_000 { 1 } else { 2 };
            let live = LiveOpts {
                wireframe: wire,
                grid: use_grid,
                zoom,
                supersample: ss,
                direction: if view_name == "custom" { custom_dir } else { None },
                section: if section_on {
                    Some(Section {
                        axis: section_axis,
                        offset: section_offset,
                        keep: "min".into(),
                    })
                } else {
                    None
                },
                explode,
                compare: if compare_on { previous_version(root) } else { None },
            };
            let rendered = render_live_scene(root, win_w, win_h, &view_name, &live);
            let (mut img, mut info) = match rendered {
                Ok(v) => v,
                Err(exc) => {
                    let msg = exc.0.lines().next().unwrap_or("Render failed").to_string();
                    let name = last_info
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("model");
                    let img = placeholder_image(win_w, win_h, "Render failed", &msg);
                    (
                        img,
                        {
                            let mut m = Map::new();
                            m.insert("name".into(), Value::String(name.to_string()));
                            m.insert("version".into(), last_info.get("version").cloned().unwrap_or(Value::from(0)));
                            Value::Object(m)
                        },
                    )
                }
            };
            if let Some(picked) = &selected {
                if let Some(obj) = info.as_object_mut() {
                    obj.insert("picked".into(), Value::String(picked.clone()));
                }
            }
            draw_chrome(&mut img, &info, root);
            frame_buf = img.data.iter().map(|c| hex(*c)).collect();
            let title = window_title(&info, root);
            window.set_title(&title);
            last_info = info;
            dirty = false;
            last_render = std::time::Instant::now();
            save_state(
                std::process::id() as i64,
                win_w,
                win_h,
                &view_name,
                az,
                el,
                zoom,
                wire,
                use_grid,
                section_on,
                section_axis,
                section_offset,
                explode,
                compare_on,
            );
        }
        if let Err(exc) = window.update_with_buffer(&frame_buf, win_w, win_h) {
            // Keep the window alive on a transient buffer error.
            let _ = exc;
            std::thread::sleep(Duration::from_millis(10));
        }
        if dirty {
            // Throttle re-renders during drags.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    save_state(
        0,
        win_w,
        win_h,
        &view_name,
        az,
        el,
        zoom,
        wire,
        use_grid,
        section_on,
        section_axis,
        section_offset,
        explode,
        compare_on,
    );
    Ok(0)
}

#[allow(dead_code)]
fn _unused(path: Option<&str>) -> Result<PathBuf> {
    let _ = process_names();
    let _ = dir_placeholder(path);
    let _ = Camera::new;
    let _ = render_view;
    err("unused")
}

fn dir_placeholder(path: Option<&str>) -> Option<PathBuf> {
    path.map(PathBuf::from)
}
