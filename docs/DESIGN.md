# recctl 设计说明与 Gemini 方案逐条评估

本文先逐条评估最初的 Implementation Plan（Gemini 生成）：哪些照做、哪些修正、哪些不做，并说明原因。后半部分是实际实现的结构。

标记：✅ 采纳 · 🔧 采纳但修正 · ❌ 不采纳 · ⏳ 属于 Assistant 侧，下一步再做

---

## 一、逐条评估

### 1. 现状对齐与设计原则

| 方案条目 | 结论 | 说明 |
|---|---|---|
| 单写入者守护进程，配置由模块维护 | ✅ | 配置只由守护进程写（`set` 经 socket 转给守护进程，原子替换 `config.conf`）。守护进程没运行时，CLI 才直接改文件。 |
| Root-only tmpfs 命令队列 `/dev/recctl/cmd/ctl` + inotify | 🔧 改为 root-only Unix socket `/dev/recctl/sock`（目录 0700、socket 0600） | 队列文件是“写了就走”，App 不知道命令有没有成功，只能乐观更新，再等 2.5 s 回读。socket 是一问一答：`start` 会直接返回成功，或者返回“麦克风已断流”“存储未解锁”“电量低”这类原因。权限一样是 root-only，而且少了 inotify 和队列文件的竞态。Assistant 的调用方式是 `su -c recctl start`，读退出码和输出。 |
| 只发明确指令，不发 `toggle` | ✅（保留一个例外） | Assistant 只应发送 `start` / `stop` / `pause` / `resume`。`toggle` 只给 KernelSU 管理器的「执行」按钮用，因为那个按钮不知道当前状态。 |
| 状态跃迁时显式广播 `key=value`，用 signature 权限保护 | ✅ | 格式与 ChgCtl 一致。只有 state / sub / reason / warn 变化时才推送，计数器的变化不推。连续多次变化会合并成最新的一次。 |
| 被动磁贴、乐观更新、长按进设置 | ⏳ | Assistant 侧下一步做。socket 有同步应答，所以磁贴不再需要“2.5 s 无推送就回读”这一步。 |
| 零系统分区挂载，`skip_mount` | ✅ | 所有文件都在 `/data/adb/modules/recctl/`，不挂载 overlay，不依赖 metamodule。 |

### 2.1 采集路线

| 方案条目 | 结论 | 说明 |
|---|---|---|
| ① Rust 守护进程 + AAudio 为主路线 | ✅ | 同意。②（直连 TinyALSA/PAL）会和 AudioReach 抢设备；③（DSP 唤醒词）不能录任意人声；④（App 前台服务）会被 HyperOS 的进程管理影响。这些判断都成立。 |
| 各路线的 mA 估计 | 🔧 当作待测值 | 方案里的“15–35 mA”这类数字没有出处。README 给出了实测方法（Phase 0 / Phase 4）。 |

### 2.2 AAudio

| 方案条目 | 结论 | 说明 |
|---|---|---|
| `POWER_SAVING` + `SHARED`，避开 FAST/MMAP | ✅ | |
| 禁用 DataCallback | ✅ | |
| 不用阻塞 `read` | ✅ | 用 `timeout=0` 的非阻塞读，一次把缓冲区读空。 |
| 2 s 缓冲 + 休眠 `min(600 ms, 容量/3)` + 批量处理 | 🔧 | 打开流后会读回实际容量。休眠用 `Condvar::wait_timeout`（带超时的 futex），不用 `clock_nanosleep`：周期仍是 600 ms，但 stop / pause / mark / recheck 能立刻唤醒线程，而且不多一次唤醒。另加了停滞看门狗：超过 4 个周期（至少 3 s）没有数据，就按断开处理并重连。 |
| Input preset 可配置，默认 `VOICE_RECOGNITION` | ✅ | `PRESET=voice_recognition|unprocessed|generic|camcorder|voice_communication|voice_performance` |
| 记录 `getHardware*` / `isMMapUsed` 校验重采样 | 🔧 | 这几个 API 在 API 34 才有，所以用 `dlsym` 按需取。结果写进每个文件 `.jsonl` 头部的 `capture` 字段，`recctl probe` 也会打印。 |
| 不链接 libaaudio | ✅（补充） | 用 `dlopen` 加载，所以同一份代码能在 Linux 主机上编译和测试。启动时开一个 binder 线程池（`ABinderProcess_startThreadPool`），否则 audioserver 的死亡通知和路由回调到不了 native 进程。这个线程平时阻塞在 binder 驱动里，不产生唤醒。 |

### 2.3 TEN VAD 与两级门控

| 方案条目 | 结论 | 说明 |
|---|---|---|
| 版本 1.0.6.10、16 KB 对齐 | ✅ 已核实 | 包版本是 1.0.6.10（`setup.py`），库内部 `ten_vad_get_version()` 返回 2.1.0。锁定 commit `d3bf5b1`，并校验 sha256。 |
| Android .so 532 KB / Linux .so 306 KB | 🔧 | 实际是 544 440 B 和 313 240 B，差别不大。 |
| 检查是否依赖 `libc++_shared.so`，必要时设 rpath | 🔧 不需要 | Android 版是静态 libc++，没有这个依赖。我们按绝对路径 `dlopen`（`$MODDIR/lib/libten_vad.so`），不需要 rpath。Linux x64 版依赖 `libc++.so.1`，所以 CI 里装了 `libc++1`。 |
| 不用 ONNX Runtime | ✅ | |
| 许可证说明 | ✅ | 个人自用符合 Apache-2.0 附加条款。刷机包里放了 `LICENSE` 和 `NOTICES`。`VadEngine` trait 留着，以后可以换别的引擎。 |
| hop 256 | ✅ | |
| 全零检测（连续 2 s `max_abs==0` → `silenced`） | ✅ | 发出 `silenced` / `restored` 事件，写进 `.jsonl` 并推送。如果此时断流标志存在，直接转为 `paused(privacy)`。 |
| RMS 预门控：静音态且低于约 −52 dBFS 时跳过 VAD，能量回升后用 pre-roll 预热 | 🔧 | 固定用 `GATE_DBFS=-55`（可配置，0 = 关闭）。没有用自适应底噪：安静房间里底噪估计本身会漂移，固定阈值更容易预测。能量回升时，从 pre-roll 里回放 16 个 hop（256 ms）预热 RNN 状态。实测在 −62 dBFS 静音段里省掉了 35% 的推理调用，人声没有丢失。 |
| 迟滞双阈值 0.55 / 0.35，`min_speech` 192 ms，pre-roll 500 ms，hangover 1500 ms | ✅ | 另加了一个保护：概率在两个阈值之间徘徊时，候选状态最多持续 2 s。 |
| `continuous` 模式 + DTX | ✅ | `VAD=continuous` |
| **实测** | — | 在 TEN VAD 官方测试集（30 段带标注音频）上，逐帧（阈值 0.5）precision 0.942、recall 0.921、F1 0.931。用出厂参数分段，标注人声有 99.9% 被存下。6 分钟“人声 + 静音/底噪”混合样本只存了 36% 的时长（包括前后缓冲）。见 `scripts/eval-vad.py`，CI 每次都会跑并设了阈值。 |

### 2.4 Opus 与输出格式

| 方案条目 | 结论 | 说明 |
|---|---|---|
| 静态 libopus 1.5.x + NEON | 🔧 1.6.1 | 用的是当前最新版 1.6.1，锁定 tag 和 commit，定点编译（输入本来就是 int16，小核上整数运算更便宜），关闭 DRED/OSCE 这些神经网络特性。arm64 上 NEON 默认就是开的。 |
| VOIP + VOICE + 最大带宽 WB、60 ms、20 kbps VBR、复杂度 3、关 FEC、只在 continuous 模式开 DTX | ✅ | 码率可调 6–64 kbps，帧长可选 20/40/60 ms。实测平均码率 19.2 kbps，约每小时人声 8.7 MB。 |
| 纯 Rust Ogg 写入器、48 kHz granule、`pre_skip = lookahead×3` | ✅ 已校验 | CRC 和 libogg 做了交叉验证。ffmpeg 解码出的时长和索引一致。解码结果和原始音频做互相关，偏移是 0 个采样，说明 pre-skip 正确。 |
| 128 KB RAM 缓冲 / 45 s 落盘 + fdatasync，静音时不写盘 | 🔧 | 满 128 KiB，或者最早一笔未写数据已经等了 `FLUSH_S`（默认 60 s），才写盘。静音期间不写盘。 |
| 断电安全 + 启动时修复 `.part` | ✅ | 每次开始录音前扫描 `.part`：用 CRC 校验截掉撕裂的页尾，补上 EOS，修好 `.jsonl` 末尾并加一条 `recovered` 记录，然后改名。`recctl recover` / `recctl repair` 可以手动执行。 |
| 文件名 `YYYYMMDD_HHMMSS_s01.opus` | 🔧 | 改成 `YYYY-MM-DD/YYYYMMDD_HHMMSS.opus`。文件开始时刻本身就不会重复，不需要序号。 |
| `.opus` 去掉静音，段间垫 300 ms；`.jsonl` 记录真实时间 | ✅ | 垫片会补齐到帧边界，所以实际是 300–360 ms，`.jsonl` 里给的是精确偏移。另外加了 `file` 头记录（编码参数和采集信息）、`end` 尾记录、`continued` 标记（同一句话跨文件时），以及 `recovered` 记录。 |
| 按 60 min / 22 MB / 15 min 长静音轮转 | ✅ 并补充 | 另外在本地零点轮转，保证每天的文件夹只放当天的录音。一句话说到一半碰到上限时，会在下一个文件里接着写，并标 `continued:1`。 |

### 2.5 CPU、唤醒锁与守卫

| 方案条目 | 结论 | 说明 |
|---|---|---|
| 从 cpufreq 找最低频的簇并绑核 | ✅ | SM8550 上就是 cpu0–2（A510）。所有核频率一样的机器（主机或虚拟机）上不绑。 |
| `nice` | ✅ | 默认 10。 |
| `sched_setattr(uclamp_max=256)` | ❌ | 线程已经绑在 A510 簇上。每 600 ms 只干几毫秒活，PELT 利用率远低于 256，这个上限根本触发不到。而且 HyperOS 的 cgroup uclamp 会覆盖进程自己的设置。为一个不起作用的设置写原始 syscall，不值得。 |
| `oom_score_adj=-300` | ✅ | |
| 空闲时零开销 | ✅ 实测 | 主线程 `poll(socket, signalfd, -1)`，不分配 VAD 和 Opus 实例。主机上实测：空闲 RSS 3.2 MB，3 秒内 0 次上下文切换。录音时 RSS 约 6 MB（匿名内存 1.4 MB），每 10 秒唤醒 16 次。 |
| 唤醒锁 / `EPOLLWAKEUP` | ❌ 不需要 | 只要有录音轨道，AudioFlinger 的 RecordThread 自己就持有唤醒锁，设备不会进入 suspend。暂停时会关闭输入流，唤醒锁也就释放了，手机可以正常休眠。这时守卫周期跟着暂停，这正是我们想要的。我们自己从不写 `/sys/power/wake_lock`，也不存在泄漏的问题。 |
| 电量、温度、空间守卫，借落盘周期检查 | 🔧 | 守卫跟在录音循环里检查，录音时每 60 s 一次，暂停时每 30 s 一次，不额外加定时器。规则：电量低于阈值**且未充电**才停止；温度过高是**暂停**（关闭麦克风），降到阈值减 3 °C 以下自动继续；空间不足、`MAX_HOURS` 到了、模块被停用或标记删除，都会停止。 |

### 3. HyperOS / Android 16 / KSU Next 的坑

| # | 方案对策 | 结论 | 说明 |
|---|---|---|---|
| 1 | uid 0 调 AAudio：先实机验证，必要时 `setPackageName` 和 `sepolicy.rule`，否则走 Plan B | 🔧 | AOSP 的 audioserver 在 `recordingAllowed()` / `startRecording()` 里，对 root uid 直接放行（`isAudioServerOrMediaServerOrSystemServerOrRootUid`），不检查 RECORD_AUDIO，也不经过 AppOps，所以不需要 `setPackageName`。KernelSU 内置策略允许所有 domain 和 `su` 之间的 binder 调用，所以不附带 `sepolicy.rule`；只有 probe 发现 `avc: denied` 时才加。小米有没有定制静音策略无法静态确认，由 `recctl probe` 和全零检测兜底。Plan B 的接口（`audio::Source` trait）已经留好。 |
| 2 | 并发抢占：检测全零 / DISCONNECTED 并退避重连 | ✅ | 退避 1→2→5→10→15→30 s，稳定 60 s 后重置。root 不是 App uid，在 UidPolicy 里永远算“活跃”，不会因为在后台被静音；但被通话之类的高优先级采集抢占时会变成全零，这时会写 `silenced` 事件。 |
| 3 | 麦克风断流：开始时拒绝；录音中开启就暂停或停止 | ✅ | 开始时拒绝；录音中开启就暂停（关闭麦克风）；解除后自动继续。Assistant 切换开关后调一次 `recctl recheck`，马上就会生效。 |
| 4 | millet 冻结 | ✅ 并补充 | 守护进程是原生 root 进程。另外补了一种情况：守护进程意外退出后，如果是由 App 的 `su` 调用 `recctl start` 自动拉起的，它会继承 App 的 cgroup，会被一起冻结或杀掉。所以启动时会主动迁到根 cgroup。 |
| 5 | 蓝牙 HFP：可锁定内置麦 | 🔧 | 我们的流不会启动 SCO，路由跟随系统策略，默认就是内置麦。NDK 拿不到设备列表（设备 ID 只在 Java 的 AudioManager 里），所以没法“锁定 builtin”。实际使用的设备 ID 会写进 `.jsonl`。 |
| 6 | 保留状态栏绿点，作为“防止忘关”的提醒 | 🔧 **重要修正** | 绿点来自 AppOps 的 RECORD_AUDIO active 状态，而 audioserver 对 root 跳过了 AppOps，所以**大概率不会出现绿点**（Phase 0 请留意确认）。提醒改由这几处承担：KernelSU 管理器里模块描述实时显示“🔴 录音中（HH:MM 开始）”、Assistant 磁贴、`MAX_HOURS=12` 兜底。 |
| 7 | FBE / FUSE / 权限 / `.nomedia` | 🔧 | 直接写 `/data/media/0`，写之前检查 `sys.user.0.ce_available`。方案写的是固定 `chown 1023:1023`、目录 0775；实际做法是新建目录**复制父目录的属主和权限**，文件属主同父目录、权限 0664。这样不管系统的目录实际是 2770 还是 0771 都对，SELinux 标签也会从父目录继承（不会先在别处建再 mv）。默认放 `.nomedia`。 |
| 8 | 广播子进程超时 | ✅ | 独立线程执行，3 s 超时后 kill 并回收；连续多次只发最新一次。 |
| 9 | 用 inotify 监听 `disable` / `remove` 立即停止；升级保留配置；卸载时刷盘、保留录音 | 🔧 | 在 60 s 守卫周期里检查 `disable` / `remove`，最迟 60 s 停止，文件会正常收尾。少一个常驻 inotify。其余照做。 |
| 10 | flock + PID + `oom_score_adj` | ✅ | 用 std 的 `File::try_lock`。 |

### 4. 结构与构建

| 方案条目 | 结论 | 说明 |
|---|---|---|
| 单二进制多入口 | ✅ | `recctl daemon` 就是守护进程，没有单独的 `recctld`。 |
| `panic=abort`、`lto=fat` | 🔧 `panic=unwind` | 录音线程万一 panic，unwind 会执行 Drop 把缓冲写盘，守护进程也能活着报告错误；用 abort 的话，最后最多 60 s 的音频会丢。LTO 照开。 |
| `build.rs` 编译 libopus 并注入 rpath | 🔧 | libopus 由 `scripts/build-opus.sh` 用 CMake 编译，`build.rs` 只负责链接，这样 CI 可以缓存。不需要 rpath，原因见上。`-z max-page-size=16384` 照加。 |
| `probe-device.sh` | 🔧 改成 `recctl probe` | 内置在二进制里，和录音走同一条打开路径，测到的就是实际录音的行为。 |
| `sepolicy.rule` | ❌（按需再加） | 见第 3 节第 1 条。 |
| 主机端测试用 x64 TEN VAD + WAV + ffmpeg 校验 | ✅ | 包括 27 个单元/集成测试：真实的守护进程进程、socket、CLI，用 WAV 以 10 倍速代替麦克风。另有测试集准确率检查和 ffmpeg 解码检查。 |

### 6. 需要拍板的问题（按方案的推荐项实现）

1. 保存位置：按 **A** 实现，`/data/media/0/Recordings/RecCtl`。想要 B（只有 root 能看到），执行 `recctl set OUT_DIR /data/adb/recctl/recordings` 即可。
2. 输出：按 **A** 实现，合并的 `.opus` 加 `.jsonl`。
3. 锁屏控制、4. 额外功能：属于 Assistant 侧 ⏳。模块侧已经准备好需要的命令：`mark`、`list`、`status --json`。
5. 模块 ID：`recctl`。

---

## 二、实际结构

```
recctl daemon（root，绑小核，nice 10）
├─ 主线程   poll(/dev/recctl/sock, signalfd, -1)：命令一问一答；SIGTERM 刷盘退出，SIGHUP 重载配置
├─ recorder 每次录音一个线程：唤醒 → 读空 AAudio → 门控/VAD/迟滞 → Opus → Ogg 缓冲 → 守卫 → 休眠
└─ notify   状态变化时：改 module.prop 描述 + cmd activity broadcast（3 s 超时）
```

```
src/
  main.rs cli.rs          入口与命令行
  daemon.rs state.rs      控制面（socket 协议、状态块、自动开始）与线程间共享状态
  recorder.rs             录音循环、守卫、重连、暂停/继续
  audio/                  Source trait；AAudio（dlopen）；WAV 测试源；probe
  pipeline.rs vad/        逐 hop 处理与迟滞分段；TEN VAD（dlopen）/ 能量 / 常开
  codec/                  libopus FFI；RFC 7845 Ogg 写入器、扫描与修复
  storage.rs              文件轮转、.jsonl、权限、恢复、清理
  config.rs               白名单配置（类型、范围、哪些可以即时生效）
  notify.rs power.rs      状态推送；小核、nice、oom、cgroup
  sys.rs log.rs json.rs timefmt.rs wav.rs   手写 FFI 和小工具（不依赖任何第三方 crate）
```

### 状态机

```
idle ──start──▶ starting ──流打开──▶ recording ◀──resume / 守卫恢复──▶ paused
  ▲                │失败(reason=open_error…)        │   sub: "" | silenced | reconnecting
  └────────────────┴──────stop / 守卫停止(reason)────┘
```

`reason` 的取值：`user` `thermal` `privacy` `battery` `storage` `storage_error` `max_hours` `disabled` `open_error` `error` `quit`

### 为什么能做到低功耗

- 空闲时：一个阻塞在 `poll` 里的进程，没有任何定时器。
- 录音时：守护进程每 600 ms 醒一次（约 1.6 次/秒），一次处理完再睡。静音时绝大多数 hop 在门控阶段就跳过了推理，也不调用编码器。磁盘大约每分钟写一次，静音时不写。
- 剩下的功耗来自 audioserver 和 HAL 自身的采集周期，以及麦克风和 DSP 链路。这部分只能靠 `PRESET` 的选择来影响，用 Phase 0 的方法实测比较。
