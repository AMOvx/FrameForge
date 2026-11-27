//! Power plans, start-with-Windows, and the Call of Duty config optimizer.

use crate::util;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;

// ------------------------------------------------------------ power plans --

#[derive(Serialize, Clone, Debug)]
pub struct PowerPlan {
    pub guid: String,
    pub name: String,
    pub active: bool,
}

pub fn power_plans() -> Vec<PowerPlan> {
    let out = util::run_hidden("powercfg.exe", &["/list"]);
    out.stdout
        .lines()
        .filter_map(|l| {
            let i = l.find("GUID: ")?;
            let rest = &l[i + 6..];
            let guid = rest.get(..36)?.to_string();
            let name = rest.find('(').and_then(|a| rest.rfind(')').map(|b| rest[a + 1..b].to_string())).unwrap_or_default();
            Some(PowerPlan { guid, name, active: l.trim_end().ends_with('*') })
        })
        .collect()
}

pub fn active_plan() -> Option<String> {
    power_plans().into_iter().find(|p| p.active).map(|p| p.guid)
}

pub fn set_plan(guid: &str) -> Result<(), String> {
    if guid.len() != 36 || !guid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err("invalid plan".into());
    }
    let o = util::run_hidden("powercfg.exe", &["/setactive", guid]);
    if o.ok { Ok(()) } else { Err(o.stderr) }
}

/// Adds the hidden "Ultimate Performance" plan and returns its new GUID.
pub fn add_ultimate_plan() -> Result<String, String> {
    if let Some(p) = power_plans().into_iter().find(|p| p.name.eq_ignore_ascii_case("Ultimate Performance")) {
        return Ok(p.guid);
    }
    let o = util::run_hidden("powercfg.exe", &["-duplicatescheme", "e9a42b02-d5df-448d-aa00-03f14749eb61"]);
    o.stdout
        .find("GUID: ")
        .and_then(|i| o.stdout.get(i + 6..i + 42))
        .map(|s| s.to_string())
        .ok_or_else(|| if o.stderr.is_empty() { "powercfg failed".into() } else { o.stderr })
}

// --------------------------------------------------- start with Windows ----

const TASK: &str = "FrameForge";

/// Scheduled task with highest privileges: starts elevated at logon with no UAC prompt.
pub fn set_autostart(on: bool) -> Result<(), String> {
    let o = if on {
        let tr = format!("\"{}\" --minimized", util::exe_path());
        util::run_hidden("schtasks.exe", &["/Create", "/F", "/TN", TASK, "/SC", "ONLOGON", "/RL", "HIGHEST", "/DELAY", "0000:15", "/TR", &tr])
    } else {
        util::run_hidden("schtasks.exe", &["/Delete", "/F", "/TN", TASK])
    };
    if o.ok || (!on && o.stderr.contains("cannot find")) {
        Ok(())
    } else {
        Err(if o.stderr.is_empty() { o.stdout } else { o.stderr })
    }
}

pub fn autostart_enabled() -> bool {
    util::run_hidden("schtasks.exe", &["/Query", "/TN", TASK]).ok
}

// -------------------------------------------------- Call of Duty configs ----

#[derive(Serialize, Clone, Debug)]
pub struct CodChange {
    pub key: String,
    pub label: String,
    pub current: String,
    pub target: String,
    pub why: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct CodConfig {
    pub path: String,
    pub game: String,
    pub gpu: String,
    pub changes: Vec<CodChange>,
    pub backups: Vec<String>,
}

/// Competitive preset for CPU/thermal-limited PCs. Only keys that exist in
/// the user's file are touched; nothing that raises GPU load is enabled.
const COD_PRESET: &[(&str, &str, &str, &str)] = &[
    ("DofEnable", "Depth of field", "Off", "Blurs the screen while aiming and costs FPS."),
    ("DofWorldDisable", "World depth of field disabled", "true", "Same as above, for the world."),
    ("EnableOfflineGameUpdater", "Background shader preload", "false", "Compiles shaders during matches, which steals CPU time from the game and causes stutter on 6-core CPUs."),
    ("MotionBlur", "Motion blur", "Off", "Costs FPS and hides enemies."),
    ("WeaponMotionBlur", "Weapon motion blur", "false", ""),
    ("EnableVelocityBasedBlur", "Velocity blur", "false", ""),
    ("DLSSFrameGeneration", "DLSS Frame Generation", "false", "Not supported on RTX 20/30 and adds input latency."),
    ("DLSSModelUI", "DLSS model", "CNN", "The Transformer model is much heavier on RTX 20/30 GPUs."),
    ("NvidiaReflex", "NVIDIA Reflex", "Enabled", "Cuts input latency. \"+ boost\" only adds heat on laptops."),
    ("VSync", "V-Sync (in game)", "disabled", ""),
    ("ShowBrass", "Ejected brass", "false", "Physics particles cost CPU."),
    ("CorpseLimit", "Corpse limit", "0", "Fewer ragdolls means less CPU work."),
    ("ParticleQuality", "Particle quality", "very low", ""),
    ("VolumetricQuality", "Volumetrics", "QUALITY_LOW", ""),
    ("ShadowQuality", "Shadow quality", "Very_Low", ""),
    ("ScreenSpaceShadowQuality", "Screen-space shadows", "Off", ""),
    ("SSRQuality", "Screen-space reflections", "Off", ""),
    ("WeatherGridVolumesQuality", "Weather volumes", "Off", ""),
    ("AmbientLightingQuality", "Ambient lighting", "Off", ""),
    ("DeferredPhysics", "Deferred physics", "Low Quality", "Physics run on the CPU."),
    ("Tessellation", "Tessellation", "0_Off", ""),
];

/// Extra DLSS fix applied only when DLSS is the selected upscaler.
const COD_DLSS: &[(&str, &str, &str, &str)] = &[
    ("ResolutionMultiplier", "Render resolution", "100", "50% render scale on top of DLSS gives an image of about 360p. When FPS is CPU-limited this only blurs the picture."),
    ("DLSSPerfModeMP", "DLSS preset", "Maximum Performance", "DLSS Performance looks far better than Ultra Performance at 1080p for the same CPU cost."),
];

fn cod_dir() -> PathBuf {
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join(r"Activision\Call of Duty\players")
}

fn parse_line(line: &str) -> Option<(String, String)> {
    let at = line.find('@')?;
    let key = line[..at].trim();
    if key.is_empty() || key.starts_with("//") {
        return None;
    }
    let eq = line.find(" = ")?;
    let rest = &line[eq + 3..];
    let val = rest.split(" //").next().unwrap_or("").trim();
    Some((key.to_string(), val.to_string()))
}

fn first_value(text: &str, key: &str) -> Option<String> {
    text.lines().filter_map(parse_line).find(|(k, _)| k == key).map(|(_, v)| v)
}

fn backups_for(path: &PathBuf) -> Vec<String> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut v: Vec<String> = fs::read_dir(util::backups_dir())
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with(&name))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.reverse();
    v
}

pub fn cod_configs() -> Vec<CodConfig> {
    let Ok(rd) = fs::read_dir(cod_dir()) else { return vec![] };
    let mut out = vec![];
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("s.1.0.cod") && name.ends_with(".txt")) {
            continue;
        }
        let path = e.path();
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let mut changes = vec![];
        let mut consider = |set: &[(&str, &str, &str, &str)]| {
            for (key, label, target, why) in set {
                if let Some(cur) = first_value(&text, key) {
                    if !cur.eq_ignore_ascii_case(target) {
                        changes.push(CodChange { key: key.to_string(), label: label.to_string(), current: cur, target: target.to_string(), why: why.to_string() });
                    }
                }
            }
        };
        consider(COD_PRESET);
        if first_value(&text, "AATechniquePreferredMP").as_deref() == Some("DLSS") {
            consider(COD_DLSS);
        }
        let game = name.trim_start_matches("s.1.0.").trim_end_matches(".txt").to_uppercase();
        out.push(CodConfig {
            path: path.to_string_lossy().to_string(),
            game,
            gpu: first_value(&text, "GPUName").unwrap_or_default(),
            changes,
            backups: backups_for(&path),
        });
    }
    out
}

pub fn cod_apply(path: &str, keys: &[String]) -> Result<usize, String> {
    let p = PathBuf::from(path);
    if p.parent() != Some(cod_dir().as_path()) {
        return Err("unexpected config path".into());
    }
    let text = fs::read_to_string(&p).map_err(|e| e.to_string())?;
    let all: Vec<_> = COD_PRESET.iter().chain(COD_DLSS.iter()).collect();
    let name = p.file_name().unwrap().to_string_lossy().to_string();
    fs::copy(&p, util::backups_dir().join(format!("{name}.{}.bak", util::date_stamp()))).map_err(|e| format!("backup failed: {e}"))?;

    let mut changed = 0;
    let crlf = text.contains("\r\n");
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            if let Some((k, _)) = parse_line(line) {
                if keys.iter().any(|x| *x == k) {
                    if let Some((_, _, target, _)) = all.iter().find(|(key, ..)| *key == k) {
                        let eq = line.find(" = ").unwrap();
                        let after = &line[eq + 3..];
                        let comment = after.find(" //").map(|i| &after[i..]).unwrap_or("");
                        changed += 1;
                        return format!("{} = {}{}", &line[..eq], target, comment);
                    }
                }
            }
            line.to_string()
        })
        .collect();
    let mut out = lines.join(if crlf { "\r\n" } else { "\n" });
    if text.ends_with('\n') {
        out.push_str(if crlf { "\r\n" } else { "\n" });
    }
    fs::write(&p, out).map_err(|e| e.to_string())?;
    Ok(changed)
}

pub fn cod_restore(path: &str, backup: &str) -> Result<(), String> {
    let p = PathBuf::from(path);
    if p.parent() != Some(cod_dir().as_path()) || backup.contains(['/', '\\']) {
        return Err("unexpected path".into());
    }
    fs::copy(util::backups_dir().join(backup), &p).map(|_| ()).map_err(|e| e.to_string())
}

pub fn game_running(names: &[String], procs: &[String]) -> Option<String> {
    names.iter().find_map(|g| {
        let g = g.trim().to_lowercase();
        let g = if g.ends_with(".exe") { g } else { format!("{g}.exe") };
        procs.iter().find(|p| **p == g).cloned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_cod_lines() {
        let (k, v) = parse_line("DofEnable@0;29449;43096 = On // one of Off, On, Script").unwrap();
        assert_eq!((k.as_str(), v.as_str()), ("DofEnable", "On"));
        let (k, v) = parse_line("RefreshRate@0;56178;35888 = 143.999").unwrap();
        assert_eq!((k.as_str(), v.as_str()), ("RefreshRate", "143.999"));
        assert!(parse_line("// Adjusts the volume").is_none());
    }
    #[test]
    fn finds_game() {
        let procs = vec!["explorer.exe".to_string(), "cod.exe".to_string()];
        assert_eq!(game_running(&["COD".into()], &procs).as_deref(), Some("cod.exe"));
    }
}
