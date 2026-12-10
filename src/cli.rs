//! Command line. Control commands talk to the daemon over /dev/recctl/sock; file tools
//! (encode / segments / vad / repair / list) run locally and use the same code as the daemon.

use crate::codec::{ogg, opus};
use crate::config::Config;
use crate::pipeline::{self, Pipeline, Sink};
use crate::storage::{self, Storage, StoreParams};
use crate::timefmt::{file_stamp, hms, now_ms};
use crate::{audio, daemon, json, paths, vad, wav};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELP: &str = "\
recctl — KernelSU Next 低功耗人声录音

录音控制（经守护进程）
  recctl start | stop | toggle      开始 / 停止 / 切换
  recctl pause | resume             暂停（关闭麦克风）/ 继续
  recctl mark [备注]                在当前时间点打标记（写入 .jsonl）
  recctl status [--kv|--json]       查看状态
  recctl recheck                    立即重新检查守卫
麦克风断流（系统麦克风静音，内置组件也听不到；外放不受影响）
  recctl mic on | off [--kv]        开启 / 解除（等到 HAL 确认静音才返回）
  recctl mic status [--kv]          当前状态：已断开 / 放行中（电话·网络通话·语音输入）
  recctl mic probe                  诊断：框架看到的音频模式、HAL 静音状态、正在录音的应用
  recctl mic restore-appops         撤销断流对应用 AppOps 的改动（卸载用，平时自动）
  放行名单与选项见 recctl config help 中的 MIC_* 项
配置
  recctl config                     列出全部配置
  recctl config help                配置项说明
  recctl get KEY | set KEY VALUE    读 / 改配置（守护进程运行时即时同步）
  recctl reload                     重新载入 config.conf
文件
  recctl list [N]                   最近 N 个录音文件（默认 20）
  recctl recover [目录]             修复断电遗留的 .part 文件
  recctl repair 文件.opus[.part]    修复单个文件（截掉撕裂的页尾、补 EOS）
诊断 / 离线
  recctl probe [秒] [--wav 文件]    以录音同样的方式打开麦克风，报告实际拿到的数据
  recctl encode 输入.wav 输出目录   用完整流水线（VAD + Opus + 索引）处理 WAV
  recctl segments 输入.wav [--raw]  打印检测到的人声段（--raw 不加前后缓冲）
  recctl vad 输入.wav               逐 16 ms 打印语音概率
  recctl log [N]                    最近 N 行日志（默认 40）
  recctl version
守护进程
  recctl daemon [--foreground]      由 service.sh 在开机时启动
  recctl restart                    重启守护进程（会先停止录音）
  recctl quit                       停止录音并退出守护进程

退出码：0 成功，1 失败，2 用法错误，3 守护进程未运行
";

enum Reply {
    Ok(String),
    Err(String),
}

fn request(line: &str, timeout: Duration) -> std::io::Result<Reply> {
    let mut s = UnixStream::connect(paths::sock())?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    s.write_all(line.as_bytes())?;
    s.write_all(b"\n")?;
    s.shutdown(std::net::Shutdown::Write)?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    if let Some(body) = out.strip_prefix("OK\n") {
        Ok(Reply::Ok(body.to_string()))
    } else if let Some(e) = out.strip_prefix("ERR ") {
        Ok(Reply::Err(e.trim_end().to_string()))
    } else if out == "OK" {
        Ok(Reply::Ok(String::new()))
    } else {
        Err(std::io::Error::other(format!("bad reply: {out:?}")))
    }
}

fn daemon_alive() -> bool {
    matches!(request("ping", Duration::from_secs(2)), Ok(Reply::Ok(_)))
}

/// service.sh starts the daemon at boot; if it is gone, start it now (detached).
fn ensure_daemon() -> bool {
    if daemon_alive() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let spawned = Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if spawned.is_err() {
        return false;
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
        if daemon_alive() {
            return true;
        }
    }
    false
}

/// The version of the daemon that answers, from its ping reply (`recctl 1.1.0 proto=1 pid=…`).
fn daemon_version() -> Option<String> {
    match request("ping", Duration::from_secs(2)) {
        Ok(Reply::Ok(b)) => b.split_whitespace().nth(1).map(str::to_string),
        _ => None,
    }
}

/// Waits until no process holds the daemon lock (an exiting daemon releases it a moment after
/// its socket is gone): a daemon started earlier would only find the old one and quit.
fn wait_lock_free(timeout: Duration) -> bool {
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths::lock_file())
    else {
        return true;
    };
    let t = Instant::now();
    loop {
        if f.try_lock().is_ok() {
            let _ = f.unlock();
            return true;
        }
        if t.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stops the daemon with "quit", which every version understands, and waits until it is gone.
fn quit_daemon() -> Result<(), String> {
    if let Ok(Reply::Err(e)) = request("quit", Duration::from_secs(25)) {
        return Err(e);
    }
    let t = Instant::now();
    while paths::sock().exists() && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    if wait_lock_free(Duration::from_secs(10)) {
        Ok(())
    } else {
        Err("旧守护进程 10 秒内没有退出".into())
    }
}

/// The daemon that runs is the one this binary belongs to. After a module update without a full
/// reboot (a soft reboot keeps root daemons running) the previous version still answers, and it
/// does not know the newer commands: replace it while it is idle; a recording is not cut short.
fn ensure_current_daemon() -> Result<(), String> {
    let Some(v) = daemon_version() else {
        return if ensure_daemon() {
            Ok(())
        } else {
            Err("无法启动守护进程，详见 recctl log".into())
        };
    };
    if v == paths::VERSION {
        return Ok(());
    }
    let state = match request("status", Duration::from_secs(3)) {
        Ok(Reply::Ok(b)) => b
            .lines()
            .find_map(|l| l.strip_prefix("state="))
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    if !state.is_empty() && state != "idle" {
        return Err(format!(
            "运行中的守护进程还是旧版 {v}（模块已是 {}），它正在录音：停止录音后再试，或重启手机",
            paths::VERSION
        ));
    }
    eprintln!("运行中的守护进程是旧版 {v}，换成 {}", paths::VERSION);
    quit_daemon()?;
    if ensure_daemon() {
        Ok(())
    } else {
        Err("无法启动守护进程，详见 recctl log".into())
    }
}

fn not_running() -> i32 {
    eprintln!("守护进程未运行（recctl daemon 或重启手机）");
    3
}

/// Sends a control command and prints the reply; status blocks are shown human-readable.
fn control(line: &str, timeout: Duration, autostart_daemon: bool) -> i32 {
    if autostart_daemon && !ensure_daemon() {
        eprintln!("无法启动守护进程，详见 recctl log");
        return 3;
    }
    match request(line, timeout) {
        Ok(Reply::Ok(body)) => {
            if body.starts_with("v=") {
                print!("{}", daemon::describe_kv(&body));
            } else {
                print!("{body}");
            }
            0
        }
        Ok(Reply::Err(e)) => {
            eprintln!("失败：{e}");
            1
        }
        Err(_) => not_running(),
    }
}

fn kv_to_json(kvs: &str) -> String {
    let mut o = json::Obj::new();
    for l in kvs.lines() {
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        o = match v.parse::<i64>() {
            Ok(n) if !v.starts_with('0') || v == "0" => o.int(k, n),
            _ => o.str(k, v),
        };
    }
    o.build()
}

/// Stops recording, restarts the daemon (picks up CPU / NICE and a new binary after upgrade).
/// Under service.sh the daemon exits with 75 and is started again at once; a daemon that was
/// started by hand is started again here.
fn cmd_restart() -> i32 {
    if daemon_alive() {
        let supervised = match request("restart", Duration::from_secs(25)) {
            Ok(Reply::Ok(body)) => body.contains("service.sh"),
            // a daemon from before 1.1 has no "restart": quit it, the current one starts below
            Ok(Reply::Err(e)) if e.starts_with("未知命令") => {
                if let Err(e) = quit_daemon() {
                    eprintln!("失败：{e}");
                    return 1;
                }
                false
            }
            Ok(Reply::Err(e)) => {
                eprintln!("失败：{e}");
                return 1;
            }
            Err(_) => false,
        };
        let t = Instant::now();
        while paths::sock().exists() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !supervised {
            wait_lock_free(Duration::from_secs(10));
        }
        let t = Instant::now();
        while supervised && t.elapsed() < Duration::from_secs(10) {
            if daemon_alive() {
                println!("守护进程已重启");
                return 0;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if ensure_daemon() {
        println!("守护进程已重启");
        0
    } else {
        eprintln!("无法启动守护进程，详见 recctl log");
        1
    }
}

fn cmd_mic(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let kv = args.iter().any(|a| a == "--kv");
    match sub {
        "probe" => match crate::mic::bridge::probe() {
            Ok(s) => {
                print!("{s}");
                0
            }
            Err(e) => {
                eprintln!("失败：{e}");
                1
            }
        },
        "restore-appops" => {
            let n = crate::mic::appops::restore_all_now();
            println!("已恢复 {n} 项 AppOps");
            0
        }
        "on" | "off" | "status" | "sync" => {
            // on: start the daemon if it is not running (it applies the cut-off). off with no
            // daemon, or with one from before 1.1 (which has no cut-off): just drop the flag,
            // nothing else of it is in effect
            let current = daemon_version().map(|v| v == paths::VERSION);
            if sub == "off" && current != Some(true) {
                let _ = std::fs::remove_file(paths::mic_flag());
                let n = crate::mic::appops::restore_all_now();
                if kv {
                    // what the daemon reports, plus the cut-off keys an old one lacks
                    let base = match request("status", Duration::from_secs(3)) {
                        Ok(Reply::Ok(b)) => b,
                        _ => format!("v={}\ndaemon=0\nstate=idle\n", paths::PROTO),
                    };
                    print!(
                        "{base}mic_proto=1\nmic_shield=0\nmic=off\ncli={}\n",
                        paths::VERSION
                    );
                } else {
                    println!(
                        "麦克风断流：关闭（守护进程未运行{}）",
                        if n > 0 { "，已恢复 AppOps" } else { "" }
                    );
                }
                return 0;
            }
            if current == Some(false) || sub == "on" {
                if let Err(e) = ensure_current_daemon() {
                    eprintln!("失败：{e}");
                    return 3;
                }
            }
            match request(&format!("mic {sub}"), Duration::from_secs(20)) {
                Ok(Reply::Ok(body)) => {
                    if kv {
                        print!("{body}");
                    } else {
                        let d = daemon::describe_kv(&body);
                        match d.lines().find(|l| l.starts_with("麦克风断流")) {
                            Some(_) => {
                                for l in d
                                    .lines()
                                    .filter(|l| l.contains("麦克风断流") || l.starts_with('⚠'))
                                {
                                    println!("{l}");
                                }
                            }
                            None => println!("麦克风断流：关闭"),
                        }
                    }
                    0
                }
                Ok(Reply::Err(e)) => {
                    eprintln!("失败：{e}");
                    1
                }
                Err(_) => not_running(),
            }
        }
        other => {
            eprintln!("用法：recctl mic on|off|status|sync [--kv] | probe | restore-appops（不认识 {other}）");
            2
        }
    }
}

fn cmd_status(args: &[String]) -> i32 {
    let mode = args.first().map(String::as_str).unwrap_or("");
    let body = match request("status", Duration::from_secs(3)) {
        Ok(Reply::Ok(b)) => b,
        Ok(Reply::Err(e)) => {
            eprintln!("失败：{e}");
            return 1;
        }
        Err(_) => {
            let (cfg, _) = Config::load(&paths::config_file());
            let flag = paths::mic_flag().exists() as i32;
            let kv = format!(
                "v={}\ndaemon=0\nstate=idle\nout_dir={}\nmic_blocked={flag}\nmic_proto=1\nmic_shield={flag}\nmic=off\nversion={}\ncli={}\n",
                paths::PROTO,
                cfg.text("OUT_DIR"),
                paths::VERSION,
                paths::VERSION
            );
            match mode {
                "--kv" => print!("{kv}"),
                "--json" | "-j" => println!("{}", kv_to_json(&kv)),
                _ => {
                    not_running();
                }
            }
            return 3;
        }
    };
    // the module's own version next to the daemon's: they differ while a daemon from before an
    // update still runs (Assistant then offers to switch it over)
    let body = format!("{body}cli={}\n", paths::VERSION);
    match mode {
        "--kv" => print!("{body}"),
        "--json" | "-j" => println!("{}", kv_to_json(&body)),
        _ => print!("{}", daemon::describe_kv(&body)),
    }
    0
}

/// get / set / config go through the daemon when it runs (live update), else the file.
fn cmd_config(cmd: &str, args: &[String]) -> i32 {
    if cmd == "config" && args.first().map(String::as_str) == Some("help") {
        print!("{}", Config::help());
        return 0;
    }
    let line = match cmd {
        "get" if args.len() == 1 => format!("get {}", args[0]),
        "set" if args.len() >= 2 => format!("set {} {}", args[0], args[1..].join(" ")),
        "config" => "config".to_string(),
        _ => {
            eprintln!("用法：recctl get KEY | recctl set KEY VALUE | recctl config [help]");
            return 2;
        }
    };
    if daemon_alive() {
        return control(&line, Duration::from_secs(5), false);
    }
    let path = paths::config_file();
    let (mut cfg, warns) = Config::load(&path);
    for w in warns {
        eprintln!("{w}");
    }
    match cmd {
        "get" => match cfg.get(&args[0].to_ascii_uppercase()) {
            Some(v) => {
                println!("{v}");
                0
            }
            None => {
                eprintln!("未知配置项：{}", args[0]);
                1
            }
        },
        "set" => {
            let key = args[0].to_ascii_uppercase();
            match cfg.set(&key, &args[1..].join(" ")) {
                Ok(v) => match cfg.save(&path) {
                    Ok(()) => {
                        println!("{key}={v}");
                        0
                    }
                    Err(e) => {
                        eprintln!("保存失败：{e}");
                        1
                    }
                },
                Err(e) => {
                    eprintln!("失败：{e}");
                    1
                }
            }
        }
        _ => {
            print!("{}", cfg.dump());
            0
        }
    }
}

fn load_config() -> Config {
    let (cfg, warns) = Config::load(&paths::config_file());
    for w in warns {
        eprintln!("配置：{w}");
    }
    cfg
}

fn cmd_list(args: &[String]) -> i32 {
    let n = args.first().and_then(|s| s.parse().ok()).unwrap_or(20usize);
    let cfg = load_config();
    let items = storage::list(Path::new(cfg.text("OUT_DIR")), n);
    if items.is_empty() {
        println!("（{} 下没有录音）", cfg.text("OUT_DIR"));
    }
    for (p, size, dur) in items {
        let d = dur.map(|ms| hms(ms / 1000)).unwrap_or_else(|| "?".into());
        println!(
            "{:>9}  {:>7.2} MB  {}",
            d,
            size as f64 / 1_048_576.0,
            p.display()
        );
    }
    0
}

fn cmd_log(args: &[String]) -> i32 {
    let n = args.first().and_then(|s| s.parse().ok()).unwrap_or(40usize);
    let mut text =
        std::fs::read_to_string(paths::log_file().with_extension("log.1")).unwrap_or_default();
    text.push_str(&std::fs::read_to_string(paths::log_file()).unwrap_or_default());
    let lines: Vec<&str> = text.lines().collect();
    for l in &lines[lines.len().saturating_sub(n)..] {
        println!("{l}");
    }
    0
}

fn cmd_repair(args: &[String]) -> i32 {
    let Some(p) = args.first() else {
        eprintln!("用法：recctl repair 文件.opus[.part]");
        return 2;
    };
    match ogg::repair(Path::new(p)) {
        Ok(r) => {
            println!(
                "音频页 {} · 截掉 {} 字节 · 时长 {:.1} s · {}",
                r.audio_pages,
                r.truncated_bytes,
                r.granule as f64 / 48_000.0,
                if r.eos_added {
                    "已补 EOS"
                } else {
                    "EOS 完好"
                }
            );
            0
        }
        Err(e) => {
            eprintln!("失败：{e}");
            1
        }
    }
}

fn cmd_recover(args: &[String]) -> i32 {
    let dir = match args.first() {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(load_config().text("OUT_DIR")),
    };
    if daemon_alive() {
        if let Ok(Reply::Ok(b)) = request("status", Duration::from_secs(2)) {
            if !b.contains("state=idle") {
                eprintln!("录音进行中，请先 recctl stop（正在写的 .part 不能动）");
                return 1;
            }
        }
    }
    let lines = storage::recover(&dir);
    if lines.is_empty() {
        println!("没有需要修复的文件");
    }
    for l in lines {
        println!("{l}");
    }
    0
}

fn cmd_probe(args: &[String]) -> i32 {
    let mut secs = 5u64;
    let mut wav_out = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--wav" {
            wav_out = it.next().map(PathBuf::from);
        } else if let Ok(n) = a.parse::<u64>() {
            secs = n.clamp(1, 120);
        }
    }
    let cfg = load_config();
    println!(
        "probe: preset={} buffer={}ms wake={}ms {}s",
        cfg.text("PRESET"),
        cfg.int("BUFFER_MS"),
        cfg.int("WAKE_MS"),
        secs
    );
    let (ok, report) = audio::probe(
        cfg.text("PRESET"),
        cfg.int("BUFFER_MS") as u64,
        cfg.int("WAKE_MS") as u64,
        secs,
        wav_out.as_deref(),
    );
    print!("{report}");
    if ok {
        0
    } else {
        1
    }
}

fn parse_vad_flag(args: &[String], cfg: &mut Config) -> Result<(), String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--vad" {
            let v = it.next().ok_or("--vad 需要参数")?;
            cfg.set("VAD", v)?;
        }
    }
    Ok(())
}

fn cmd_encode(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("用法：recctl encode 输入.wav 输出目录 [--vad tenvad|energy|continuous]");
        return 2;
    }
    let samples = match wav::read_16k_mono(Path::new(&args[0])) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut cfg = load_config();
    let out = PathBuf::from(&args[1]);
    let _ = std::fs::create_dir_all(&out);
    let out = std::fs::canonicalize(&out).unwrap_or(out);
    if let Err(e) = cfg
        .set("OUT_DIR", &out.to_string_lossy())
        .and_then(|_| parse_vad_flag(&args[2..], &mut cfg).map(|_| String::new()))
    {
        eprintln!("{e}");
        return 2;
    }
    if let Err(e) = storage::prepare_out_dir(&out, false) {
        eprintln!("{e}");
        return 1;
    }
    let (engine, warn) = vad::make(cfg.text("VAD"), &paths::tenvad_lib());
    if let Some(w) = warn {
        eprintln!("{w}");
    }
    let start = now_ms();
    let name = engine.name();
    let meta = json::Obj::new().str("source", &args[0]).build();
    let store = match Storage::new(StoreParams::from_config(
        &cfg,
        file_stamp(start).1,
        name.clone(),
        meta,
    )) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut pl = Pipeline::new(engine, store, pipeline::Params::from_config(&cfg));
    let t = Instant::now();
    let chunk = 9600; // 600 ms, like the live loop
    let mut fed = 0usize;
    for c in samples.chunks(chunk) {
        fed += c.len();
        pl.push(c, start + (fed as i64 * 1000 / 16_000));
        pl.sink.maybe_flush(false);
    }
    pl.discontinuity();
    let end = start + (fed as i64 * 1000 / 16_000);
    pl.sink.finish("eof", end);
    if let Some(e) = &pl.sink.error {
        eprintln!("写入失败：{e}");
        return 1;
    }
    let st = &pl.sink.stats;
    let secs = samples.len() as f64 / 16_000.0;
    let cpu = t.elapsed().as_secs_f64();
    println!(
        "输入 {:.1} s → 人声 {:.1} s（{:.0}%），{} 段，{} 字节；VAD {} · 调用 {}/{} hop · 处理耗时 {:.2} s（{:.0}× 实时）",
        secs,
        st.speech_ms as f64 / 1000.0,
        st.speech_ms as f64 / 10.0 / secs.max(0.001),
        st.segments,
        st.bytes,
        name,
        pl.counters.vad_calls,
        pl.counters.hops,
        cpu,
        secs / cpu.max(1e-6)
    );
    for p in &pl.sink.closed {
        println!("{}", p.display());
    }
    0
}

/// Collects segment boundaries instead of encoding.
struct SegSink {
    start: i64,
    samples: usize,
    segs: Vec<(i64, i64, usize, f32, f32)>,
}

impl Sink for SegSink {
    fn begin(&mut self, wall_ms: i64) {
        self.start = wall_ms;
        self.samples = 0;
    }
    fn audio(&mut self, s: &[i16]) {
        self.samples += s.len();
    }
    fn end(&mut self, wall_end_ms: i64, avg_prob: f32, peak_dbfs: f32) {
        self.segs
            .push((self.start, wall_end_ms, self.samples, avg_prob, peak_dbfs));
    }
}

fn cmd_segments(args: &[String]) -> i32 {
    let Some(input) = args.first() else {
        eprintln!("用法：recctl segments 输入.wav [--raw] [--vad tenvad|energy]");
        return 2;
    };
    let samples = match wav::read_16k_mono(Path::new(input)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut cfg = load_config();
    if let Err(e) = parse_vad_flag(&args[1..], &mut cfg) {
        eprintln!("{e}");
        return 2;
    }
    let mut p = pipeline::Params::from_config(&cfg);
    if args.iter().any(|a| a == "--raw") {
        p.pre_roll_hops = 0;
        p.hangover_hops = 1;
        p.min_speech_hops = 1;
        p.gate_dbfs = None;
    }
    let (engine, warn) = vad::make(cfg.text("VAD"), &paths::tenvad_lib());
    if let Some(w) = warn {
        eprintln!("{w}");
    }
    let mut pl = Pipeline::new(
        engine,
        SegSink {
            start: 0,
            samples: 0,
            segs: Vec::new(),
        },
        p,
    );
    let mut fed = 0usize;
    for c in samples.chunks(9600) {
        fed += c.len();
        pl.push(c, fed as i64 * 1000 / 16_000);
    }
    pl.discontinuity();
    println!(
        "# start_s end_s dur_s avg_prob peak_dbfs  (vad={})",
        pl.vad_name()
    );
    for (s, e, n, prob, peak) in &pl.sink.segs {
        println!(
            "{:.3} {:.3} {:.3} {:.2} {:.1}",
            *s as f64 / 1000.0,
            *e as f64 / 1000.0,
            *n as f64 / 16_000.0,
            prob,
            peak
        );
    }
    0
}

fn cmd_vad(args: &[String]) -> i32 {
    let Some(input) = args.first() else {
        eprintln!("用法：recctl vad 输入.wav [--vad tenvad|energy]");
        return 2;
    };
    let samples = match wav::read_16k_mono(Path::new(input)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut cfg = load_config();
    if let Err(e) = parse_vad_flag(&args[1..], &mut cfg) {
        eprintln!("{e}");
        return 2;
    }
    let (mut engine, warn) = vad::make(cfg.text("VAD"), &paths::tenvad_lib());
    if let Some(w) = warn {
        eprintln!("{w}");
    }
    let mut out = String::with_capacity(samples.len() / 16);
    for (i, h) in samples.chunks_exact(vad::HOP).enumerate() {
        out.push_str(&format!(
            "{:.3} {:.4}\n",
            (i * vad::HOP) as f64 / 16_000.0,
            engine.prob(h)
        ));
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    0
}

fn cmd_version() -> i32 {
    println!("recctl {} (proto {})", paths::VERSION, paths::PROTO);
    println!("{}", opus::version());
    let lib = paths::tenvad_lib();
    match vad::tenvad::version(&lib) {
        Some(v) => println!("TEN VAD {v} ({})", lib.display()),
        None => println!("TEN VAD 不可用（{}）", lib.display()),
    }
    0
}

pub fn main(args: Vec<String>) -> i32 {
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    match cmd {
        "start" => control("start", Duration::from_secs(15), true),
        "toggle" => control("toggle", Duration::from_secs(25), true),
        "stop" => control("stop", Duration::from_secs(25), false),
        "pause" => control("pause", Duration::from_secs(10), false),
        "resume" => control("resume", Duration::from_secs(10), false),
        "mark" => control(
            &format!("mark {}", rest.join(" ")),
            Duration::from_secs(5),
            false,
        ),
        "reload" => control("reload", Duration::from_secs(5), false),
        "quit" => control("quit", Duration::from_secs(25), false),
        "ping" => control("ping", Duration::from_secs(2), false),
        "recheck" => control("recheck", Duration::from_secs(5), false),
        "restart" => cmd_restart(),
        "mic" => cmd_mic(rest),
        "status" => cmd_status(rest),
        "get" | "set" | "config" => cmd_config(cmd, rest),
        "list" => cmd_list(rest),
        "log" => cmd_log(rest),
        "repair" => cmd_repair(rest),
        "recover" => cmd_recover(rest),
        "probe" => cmd_probe(rest),
        "encode" => cmd_encode(rest),
        "segments" => cmd_segments(rest),
        "vad" => cmd_vad(rest),
        "version" | "--version" | "-V" => cmd_version(),
        "daemon" => daemon::run(rest.iter().any(|a| a == "--foreground" || a == "-f")),
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            0
        }
        other => {
            eprintln!("未知命令：{other}\n");
            eprint!("{HELP}");
            2
        }
    }
}
