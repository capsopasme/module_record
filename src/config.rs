//! /data/adb/recctl/config.conf — KEY=value lines, validated against a whitelist.
//! The daemon is the only writer (CLI `set` goes through its socket); writes are atomic
//! (tmp + fsync + rename). Unknown keys and invalid values are dropped with a warning.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

#[derive(Clone, Copy)]
enum Kind {
    Int(i64, i64),
    Float(f64, f64),
    Choice(&'static [&'static str]),
    Bool,
    AbsPath,
    /// comma-separated Android package names, may be empty
    PkgList,
}

struct KeyDef {
    key: &'static str,
    kind: Kind,
    default: &'static str,
    help: &'static str,
    /// applies to a running recording at once (otherwise from the next start)
    live: bool,
}

pub const PRESETS: &[&str] = &[
    "voice_recognition",
    "unprocessed",
    "generic",
    "camcorder",
    "voice_communication",
    "voice_performance",
];

const KEYS: &[KeyDef] = &[
    // ---- capture
    KeyDef { key: "PRESET", kind: Kind::Choice(PRESETS), default: "voice_recognition", live: false,
        help: "麦克风输入预设：voice_recognition=少处理单麦(推荐) unprocessed=原始信号 generic=系统默认降噪" },
    KeyDef { key: "BUFFER_MS", kind: Kind::Int(500, 8000), default: "2000", live: false,
        help: "AAudio 输入缓冲容量（毫秒），守护进程在两次唤醒之间由它兜住数据" },
    KeyDef { key: "WAKE_MS", kind: Kind::Int(100, 2000), default: "600", live: false,
        help: "批量排空间隔（毫秒），实际取 min(WAKE_MS, 缓冲容量/3)" },
    // ---- VAD
    KeyDef { key: "VAD", kind: Kind::Choice(&["tenvad", "energy", "continuous"]), default: "tenvad", live: false,
        help: "人声检测：tenvad=只存人声(推荐) energy=能量检测(备用) continuous=全程录音(开 DTX)" },
    KeyDef { key: "VAD_START", kind: Kind::Float(0.05, 0.99), default: "0.55", live: false,
        help: "进入说话的概率阈值" },
    KeyDef { key: "VAD_END", kind: Kind::Float(0.01, 0.95), default: "0.35", live: false,
        help: "维持说话的概率阈值（须 ≤ VAD_START）" },
    KeyDef { key: "MIN_SPEECH_MS", kind: Kind::Int(16, 2000), default: "192", live: false,
        help: "超过 VAD_START 累计这么久才算开口（滤掉敲击、关门声）" },
    KeyDef { key: "PRE_ROLL_MS", kind: Kind::Int(0, 2000), default: "500", live: false,
        help: "开口前保留的音频（句首气口与首字）" },
    KeyDef { key: "HANGOVER_MS", kind: Kind::Int(160, 10000), default: "1500", live: false,
        help: "说话停顿多久才结束一段" },
    KeyDef { key: "GATE_DBFS", kind: Kind::Int(-90, 0), default: "-55", live: false,
        help: "静音时电平低于此值跳过 VAD 推理，0=关闭能量预门控" },
    // ---- encoder
    KeyDef { key: "BITRATE_KBPS", kind: Kind::Int(6, 64), default: "20", live: false,
        help: "Opus 码率（kbps，VBR）" },
    KeyDef { key: "COMPLEXITY", kind: Kind::Int(0, 10), default: "3", live: false,
        help: "Opus 编码复杂度 0-10" },
    KeyDef { key: "FRAME_MS", kind: Kind::Choice(&["20", "40", "60"]), default: "60", live: false,
        help: "Opus 帧长（毫秒）" },
    KeyDef { key: "GAP_MS", kind: Kind::Int(0, 2000), default: "300", live: false,
        help: "同一文件里两段人声之间垫的静音（毫秒）" },
    // ---- files
    KeyDef { key: "OUT_DIR", kind: Kind::AbsPath, default: "/data/media/0/Recordings/RecCtl", live: false,
        help: "录音目录（/data/media/0 即内部存储 /sdcard）" },
    KeyDef { key: "NOMEDIA", kind: Kind::Bool, default: "1", live: false,
        help: "在录音目录放 .nomedia，防止音乐播放器扫描" },
    KeyDef { key: "SPLIT_SILENCE_MIN", kind: Kind::Int(0, 1440), default: "15", live: false,
        help: "静音超过这么多分钟后，下一段人声另起新文件，0=不按静音分文件" },
    KeyDef { key: "MAX_FILE_MIN", kind: Kind::Int(5, 600), default: "60", live: false,
        help: "单文件最长音频时长（分钟）" },
    KeyDef { key: "MAX_FILE_MB", kind: Kind::Int(1, 2000), default: "22", live: false,
        help: "单文件最大体积（MB）" },
    KeyDef { key: "FLUSH_S", kind: Kind::Int(5, 300), default: "60", live: false,
        help: "缓冲音频最长多久写一次盘（秒）；静音时不写盘" },
    KeyDef { key: "RETAIN_DAYS", kind: Kind::Int(0, 3650), default: "0", live: false,
        help: "开始录音时删除早于这么多天的日期目录，0=永不自动删除" },
    // ---- guards (live)
    KeyDef { key: "MIN_BATTERY", kind: Kind::Int(0, 50), default: "10", live: true,
        help: "未插电且电量低于此值时停止录音，0=不检查" },
    KeyDef { key: "MAX_TEMP_C", kind: Kind::Int(0, 60), default: "43", live: true,
        help: "电池温度高于此值暂停，降 3°C 后自动继续，0=不检查" },
    KeyDef { key: "MIN_FREE_MB", kind: Kind::Int(0, 100000), default: "500", live: true,
        help: "剩余空间低于此值停止录音" },
    KeyDef { key: "MAX_HOURS", kind: Kind::Int(0, 72), default: "12", live: true,
        help: "单次录音最长小时数（防止忘关），0=不限" },
    KeyDef { key: "PAUSE_ON_MIC_BLOCK", kind: Kind::Bool, default: "1", live: true,
        help: "Assistant 麦克风断流开启时拒绝开始，录音中则暂停、解除后自动继续" },
    // ---- microphone cut-off (recctl mic on|off)
    KeyDef { key: "MIC_CALL_APPS", kind: Kind::PkgList, default: "com.tencent.mm,com.tencent.mobileqq,com.tencent.tim", live: true,
        help: "麦克风断流时，这些应用的网络通话自动放行（通话模式下录音才算；语音消息不放行）。逗号分隔，留空=只放行电话" },
    KeyDef { key: "MIC_IME_APPS", kind: Kind::PkgList, default: "io.github.capsopasme.audioinput,org.fcitx.fcitx5.android,io.github.capsopasme.assistant", live: true,
        help: "麦克风断流时，这些语音输入法和助手开始录音即放行，停止 1 秒后恢复断流。逗号分隔，留空=都不放行" },
    KeyDef { key: "MIC_IME_MAX_S", kind: Kind::Int(10, 1800), default: "180", live: true,
        help: "语音输入单次连续放行最长秒数，超时后断开直到它停止录音" },
    KeyDef { key: "MIC_DENY_APPS", kind: Kind::PkgList, default: "com.miui.voicetrigger,com.miui.voiceassist", live: true,
        help: "麦克风断流期间禁止这些应用录音（AppOps，含语音唤醒后的录音），解除断流时恢复原状。逗号分隔" },
    KeyDef { key: "MIC_TRIPWIRE", kind: Kind::Bool, default: "1", live: true,
        help: "麦克风断流期间监视 codec 采集开关：每次有采集开始都再静音一次，并记录系统看不到的采集" },
    KeyDef { key: "NOTIFY", kind: Kind::Bool, default: "1", live: true,
        help: "状态变化时向 Assistant 推送广播" },
    KeyDef { key: "AUTOSTART", kind: Kind::Bool, default: "0", live: true,
        help: "开机后自动开始录音（等到首次解锁屏幕、存储可用后才开始）" },
    // ---- process
    KeyDef { key: "CPU", kind: Kind::Choice(&["little", "all"]), default: "little", live: false,
        help: "守护进程绑定的 CPU：little=最低频簇小核 all=不限制（重启守护进程生效）" },
    KeyDef { key: "NICE", kind: Kind::Int(0, 19), default: "10", live: false,
        help: "守护进程 nice 值（重启守护进程生效）" },
];

/// Revision of the settings file. The file is written out in full on first start and kept across
/// module updates, so a changed default never reaches an existing installation by itself: every
/// such change is one step in [`Config::migrate`], applied once (the revision reached is kept in
/// paths::config_rev). Once, so that a user who undoes it afterwards is not overruled.
pub const REVISION: u32 = 2;

/// MIC_IME_APPS as shipped before revision 2
const IME_APPS_REV1: &str = "io.github.capsopasme.audioinput,org.fcitx.fcitx5.android";
const ASSISTANT: &str = "io.github.capsopasme.assistant";

fn def(key: &str) -> Option<&'static KeyDef> {
    KEYS.iter().find(|d| d.key == key)
}

pub fn is_live(key: &str) -> bool {
    def(key).map(|d| d.live).unwrap_or(false)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    values: BTreeMap<&'static str, String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            values: KEYS
                .iter()
                .map(|d| (d.key, d.default.to_string()))
                .collect(),
        }
    }
}

fn validate(d: &KeyDef, raw: &str) -> Result<String, String> {
    let v = raw.trim();
    match d.kind {
        Kind::Int(lo, hi) => {
            let n: i64 = v.parse().map_err(|_| format!("{} 需要整数", d.key))?;
            if n < lo || n > hi {
                return Err(format!("{} 范围 {lo}..{hi}", d.key));
            }
            Ok(n.to_string())
        }
        Kind::Float(lo, hi) => {
            let n: f64 = v.parse().map_err(|_| format!("{} 需要小数", d.key))?;
            if !n.is_finite() || n < lo || n > hi {
                return Err(format!("{} 范围 {lo}..{hi}", d.key));
            }
            Ok(v.to_string())
        }
        Kind::Choice(opts) => {
            let l = v.to_ascii_lowercase();
            if opts.contains(&l.as_str()) {
                Ok(l)
            } else {
                Err(format!("{} 可选：{}", d.key, opts.join(" | ")))
            }
        }
        Kind::Bool => match v.to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => Ok("1".into()),
            "0" | "off" | "false" | "no" => Ok("0".into()),
            _ => Err(format!("{} 需要 0 或 1", d.key)),
        },
        Kind::PkgList => {
            let mut out: Vec<&str> = Vec::new();
            for p in v.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let ok = p.contains('.')
                    && p.len() <= 255
                    && p.split('.').all(|seg| {
                        !seg.is_empty()
                            && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    });
                if !ok {
                    return Err(format!("{} 里的 {p} 不是包名", d.key));
                }
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            Ok(out.join(","))
        }
        Kind::AbsPath => {
            let p = v.trim_end_matches('/');
            if !p.starts_with('/')
                || p.len() < 2
                || p.split('/').any(|c| c == "..")
                || p.contains('\n')
            {
                return Err(format!("{} 需要绝对路径", d.key));
            }
            if [
                "/",
                "/data",
                "/data/media",
                "/data/media/0",
                "/sdcard",
                "/storage/emulated/0",
                "/data/adb",
            ]
            .contains(&p)
            {
                return Err(format!("{} 不能是系统根目录，请用子目录", d.key));
            }
            // read-only / virtual / replaced-on-update locations
            const DENY: &[&str] = &[
                "/system",
                "/vendor",
                "/product",
                "/odm",
                "/system_ext",
                "/apex",
                "/proc",
                "/sys",
                "/dev",
                "/data/adb/modules",
                "/data/adb/modules_update",
                "/data/adb/ksu",
                "/data/adb/ap",
                "/data/adb/magisk",
            ];
            if DENY
                .iter()
                .any(|r| p == *r || p.starts_with(&format!("{r}/")))
            {
                return Err(format!(
                    "{} 不能放在 {p}（只读、虚拟或会被覆盖的位置）",
                    d.key
                ));
            }
            Ok(p.to_string())
        }
    }
}

impl Config {
    /// Parses config text; returns the config plus warnings for dropped lines.
    pub fn parse(text: &str) -> (Config, Vec<String>) {
        let mut c = Config::default();
        let mut warns = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                warns.push(format!("第 {} 行无法解析：{line}", n + 1));
                continue;
            };
            let k = k.trim().to_ascii_uppercase();
            match def(&k) {
                None => warns.push(format!("未知配置项 {k}（已忽略）")),
                Some(d) => match validate(d, v) {
                    Ok(v) => {
                        c.values.insert(d.key, v);
                    }
                    Err(e) => warns.push(format!("{e}（已用默认值 {}）", d.default)),
                },
            }
        }
        if c.float("VAD_END") > c.float("VAD_START") {
            warns.push("VAD_END 大于 VAD_START，已改为与 VAD_START 相同".into());
            let s = c.values["VAD_START"].clone();
            c.values.insert("VAD_END", s);
        }
        (c, warns)
    }

    pub fn load(path: &Path) -> (Config, Vec<String>) {
        match std::fs::read_to_string(path) {
            Ok(t) => Config::parse(&t),
            Err(_) => (Config::default(), Vec::new()),
        }
    }

    /// Validates and sets one key. Returns the normalized value.
    pub fn set(&mut self, key: &str, value: &str) -> Result<String, String> {
        let k = key.trim().to_ascii_uppercase();
        let d = def(&k).ok_or_else(|| format!("未知配置项 {k}"))?;
        let v = validate(d, value)?;
        let mut next = self.clone();
        next.values.insert(d.key, v.clone());
        if next.float("VAD_END") > next.float("VAD_START") {
            return Err("VAD_END 不能大于 VAD_START".into());
        }
        *self = next;
        Ok(v)
    }

    /// Brings settings from an older revision up to date; returns what was done, for the log.
    /// Only values still at their old default are touched: an edited list is the user's decision.
    pub fn migrate(&mut self, from: u32) -> Vec<String> {
        let mut notes = Vec::new();
        if from < 2 {
            // Assistant's dictation gets a window like a voice input method
            let new = def("MIC_IME_APPS").map_or("", |d| d.default);
            let cur = self.text("MIC_IME_APPS");
            if cur == IME_APPS_REV1 {
                self.values.insert("MIC_IME_APPS", new.to_string());
                notes.push(format!("MIC_IME_APPS={new} (was the old default)"));
            } else if !cur.split(',').any(|p| p == ASSISTANT) {
                notes.push(format!(
                    "MIC_IME_APPS={cur} was edited, left as it is: {ASSISTANT} stays cut off"
                ));
            }
        }
        notes
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key.to_ascii_uppercase().as_str())
            .map(|s| s.as_str())
    }

    fn raw(&self, key: &str) -> &str {
        self.values
            .get(key)
            .unwrap_or_else(|| panic!("config key {key} not defined"))
    }
    pub fn int(&self, key: &str) -> i64 {
        self.raw(key).parse().unwrap_or(0)
    }
    pub fn float(&self, key: &str) -> f64 {
        self.raw(key).parse().unwrap_or(0.0)
    }
    pub fn flag(&self, key: &str) -> bool {
        self.raw(key) == "1"
    }
    pub fn text(&self, key: &str) -> &str {
        self.raw(key)
    }

    /// Canonical file content with a comment per key.
    pub fn serialize(&self) -> String {
        let mut s = String::from(
            "# RecCtl 配置（由守护进程维护；手改后执行 recctl reload，或用 recctl set KEY VALUE）\n\n",
        );
        for d in KEYS {
            s.push_str(&format!("# {}\n{}={}\n", d.help, d.key, self.raw(d.key)));
        }
        s
    }

    /// KEY=value lines without comments (CLI `get`).
    pub fn dump(&self) -> String {
        KEYS.iter()
            .map(|d| format!("{}={}\n", d.key, self.raw(d.key)))
            .collect()
    }

    pub fn help() -> String {
        KEYS.iter()
            .map(|d| {
                let range = match d.kind {
                    Kind::Int(a, b) => format!("{a}..{b}"),
                    Kind::Float(a, b) => format!("{a}..{b}"),
                    Kind::Choice(o) => o.join("|"),
                    Kind::Bool => "0|1".into(),
                    Kind::AbsPath => "绝对路径".into(),
                    Kind::PkgList => "包名,包名".into(),
                };
                format!(
                    "  {:<19} [{}] 默认 {}{}\n      {}\n",
                    d.key,
                    range,
                    d.default,
                    if d.live { "（即时生效）" } else { "" },
                    d.help
                )
            })
            .collect()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("conf.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(self.serialize().as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_roundtrip() {
        let c = Config::default();
        let (c2, w) = Config::parse(&c.serialize());
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c, c2);
        assert_eq!(c.int("BITRATE_KBPS"), 20);
        assert_eq!(c.text("VAD"), "tenvad");
        assert!(c.flag("NOMEDIA"));
    }

    #[test]
    fn validation() {
        let mut c = Config::default();
        assert_eq!(c.set("bitrate_kbps", " 16 ").unwrap(), "16");
        assert!(c.set("BITRATE_KBPS", "1000").is_err());
        assert!(c.set("VAD", "silero").is_err());
        assert_eq!(c.set("VAD", "Continuous").unwrap(), "continuous");
        assert!(c.set("VAD_END", "0.9").is_err());
        assert!(c.set("OUT_DIR", "/data/media/0").is_err());
        assert!(c.set("OUT_DIR", "relative/x").is_err());
        assert!(c.set("OUT_DIR", "/data/media/0/../x").is_err());
        assert_eq!(
            c.set("OUT_DIR", "/data/media/0/Rec/").unwrap(),
            "/data/media/0/Rec"
        );
        assert_eq!(c.set("NOMEDIA", "off").unwrap(), "0");
        assert_eq!(
            c.set(
                "MIC_CALL_APPS",
                " com.tencent.mm , org.x_y.z,com.tencent.mm "
            )
            .unwrap(),
            "com.tencent.mm,org.x_y.z"
        );
        assert_eq!(c.set("MIC_IME_APPS", "").unwrap(), "");
        assert!(c.set("MIC_DENY_APPS", "com.x;rm -rf").is_err());
        assert!(c.set("MIC_DENY_APPS", "nodot").is_err());
        assert!(c.set("NOPE", "1").is_err());
    }

    #[test]
    fn migrates_only_untouched_values() {
        let list = |c: &Config| c.text("MIC_IME_APPS").to_string();
        let new = list(&Config::default());
        assert!(new.ends_with(",io.github.capsopasme.assistant"));

        // written out by 1.1.x
        let (mut c, _) = Config::parse(&format!("MIC_IME_APPS={IME_APPS_REV1}\nBITRATE_KBPS=32\n"));
        assert_eq!(c.migrate(1).len(), 1);
        assert_eq!(list(&c), new);
        assert_eq!(c.int("BITRATE_KBPS"), 32);
        // a file from before the cut-off has no such line: the default applies, nothing to do
        let (mut c, _) = Config::parse("BITRATE_KBPS=32\n");
        assert!(c.migrate(1).is_empty());
        assert_eq!(list(&c), new);
        // edited or emptied: left alone, with a note
        for v in ["", "com.example.ime"] {
            let (mut c, _) = Config::parse(&format!("MIC_IME_APPS={v}\n"));
            assert_eq!(c.migrate(1).len(), 1);
            assert_eq!(list(&c), v);
        }
        // added by hand before the update
        let (mut c, _) =
            Config::parse("MIC_IME_APPS=com.example.ime,io.github.capsopasme.assistant\n");
        assert!(c.migrate(1).is_empty());
        // taken out again after the update: stays out
        let (mut c, _) = Config::parse(&format!("MIC_IME_APPS={IME_APPS_REV1}\n"));
        assert!(c.migrate(REVISION).is_empty());
        assert_eq!(list(&c), IME_APPS_REV1);
    }

    #[test]
    fn parse_warns_and_keeps_defaults() {
        let (c, w) = Config::parse("BITRATE_KBPS=abc\nFOO=1\nbroken\nVAD_START=0.4\nVAD_END=0.5\n");
        assert_eq!(c.int("BITRATE_KBPS"), 20);
        assert_eq!(c.text("VAD_END"), "0.4");
        assert_eq!(w.len(), 4);
    }
}
