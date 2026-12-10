//! Package ↔ app id from /data/system/packages.list, and the users that have a package
//! (/data/user_de/<user>/<package>). Plain text files readable by root: no framework call, so the
//! allow lists resolve even before the system has finished booting.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

fn packages_list() -> PathBuf {
    match std::env::var_os("RECCTL_PACKAGES_LIST") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from("/data/system/packages.list"),
    }
}

fn user_de() -> PathBuf {
    match std::env::var_os("RECCTL_USER_DE") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from("/data/user_de"),
    }
}

/// package → app id (uid of user 0), and app id → first package (for logs).
#[derive(Clone, Debug, Default)]
pub struct Packages {
    pub by_name: HashMap<String, u32>,
    pub by_app: HashMap<u32, String>,
}

pub fn parse(text: &str) -> Packages {
    let mut p = Packages::default();
    for l in text.lines() {
        let mut it = l.split_whitespace();
        let (Some(name), Some(uid)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(uid) = uid.parse::<u32>() else {
            continue;
        };
        p.by_name.insert(name.to_string(), uid % 100_000);
        p.by_app
            .entry(uid % 100_000)
            .or_insert_with(|| name.to_string());
    }
    p
}

pub fn load() -> Packages {
    parse(&std::fs::read_to_string(packages_list()).unwrap_or_default())
}

/// When packages.list last changed (the system rewrites it on every install, update and
/// uninstall): a reinstalled app gets a new uid.
pub fn stamp() -> Option<std::time::SystemTime> {
    std::fs::metadata(packages_list()).ok()?.modified().ok()
}

impl Packages {
    pub fn app_ids(&self, names: &[String]) -> HashSet<u32> {
        names
            .iter()
            .filter_map(|n| self.by_name.get(n).copied())
            .collect()
    }

    /// A readable name for a uid: "com.tencent.mm", "com.tencent.mm@999", "uid 1041".
    pub fn label(&self, uid: u32, reported: &str) -> String {
        let user = uid / 100_000;
        let name = if !reported.is_empty() && reported != "-" {
            reported.to_string()
        } else if let Some(n) = self.by_app.get(&(uid % 100_000)) {
            n.clone()
        } else {
            return format!("uid {uid}");
        };
        if user == 0 {
            name
        } else {
            format!("{name}@{user}")
        }
    }

    pub fn name_of(&self, uid: u32) -> Option<&str> {
        self.by_app.get(&(uid % 100_000)).map(|s| s.as_str())
    }
}

/// Users (0, 10, 999 …) in which `pkg` is installed.
pub fn users_with(pkg: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(user_de()) else {
        return out;
    };
    for e in rd.flatten() {
        let Some(u) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if e.path().join(pkg).is_dir() {
            out.push(u);
        }
    }
    out.sort_unstable();
    out
}

/// "a,b , c" → ["a","b","c"] (config values are validated package lists).
pub fn split(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_packages_list() {
        let p = parse(
            "com.tencent.mm 10123 0 /data/user/0/com.tencent.mm default:targetSdkVersion=34 3002,3003 0 1\n\
             android 1000 0 /data/system platform:privapp 1065 0 1\n\
             com.android.shell 2000 0 /data/user_de/0/com.android.shell platform 3002 0 1\n\
             broken line\n",
        );
        assert_eq!(p.by_name["com.tencent.mm"], 10123);
        assert_eq!(p.app_ids(&split("com.tencent.mm, nope ,android")).len(), 2);
        assert_eq!(p.label(99_910_123, "-"), "com.tencent.mm@999");
        assert_eq!(p.label(1041, ""), "uid 1041");
        assert_eq!(p.label(10123, "com.tencent.mm"), "com.tencent.mm");
    }
}
