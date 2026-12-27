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
├─ notify   状态变化时：改 module.prop 描述 + cmd activity broadcast（3 s 超时）
└─ mic      麦克风断流：poll(辅助进程输出, ALSA 控件事件, 控制命令)；策略、静音、AppOps
     └─ micbridge（app_process，只在断流开启时存在）：框架回调 → 状态行；mute / lock 命令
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
  mic/                    麦克风断流：mod（工作线程）policy（放行判定，纯函数）bridge（辅助进程与协议）
                          appops（快照与还原）tripwire（ALSA 控件事件）pkgs（packages.list）
bridge/                   micbridge.dex 的 Java 源码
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

---

## 三、麦克风断流（v1.1）

### 为什么原来的断流没有生效

Assistant 原来用 `cmd sensor_privacy` 打开 AOSP 的麦克风隐私开关。HyperOS 3 在小米 13 上把 `config_supportsMicToggle` 设成了 false，这个开关在框架里直接是空操作：系统组件和应用都照常能录。

### 选定的做法：HAL 静音 + AppOps 锁 + 事件联动

| 层 | 做什么 | 依据（Phase 0 实测 / 源码） |
|---|---|---|
| 静音 | `AudioService.setMicrophoneMute(true)` → `AudioFlinger::setMicMute`（所有硬件设备）→ 高通 HAL `AudioDevice::SetMicMute`：通话上行和每条采集流都在 DSP 里打 `MUTE_TAG` | 断流时录到的是精确的 0，不是“很小的声音” |
| 锁 | `IAppOpsService.setUserRestriction(OP_MUTE_MICROPHONE, true, token, USER_ALL)` | 锁住期间，谁调用 `setMicrophoneMute(false)` 都没用，包括 Telecom 和系统组件。token 是辅助进程持有的 Binder，进程一死，限制自动解除 |
| 补 MMAP | 每出现一条新录音（以及 codec 绊线触发时），重新下发一次 `mute 1` | 高通 HAL 的 `StreamInPrimary::Start()` 在 MMAP 路径上不应用 `mute_`；重新下发会经 `pal_stream_handle_` 静音正在运行的流 |
| 放行 | 先解锁再取消静音；断开时先静音再加锁 | 顺序反了会被自己的锁挡住 |
| 唤醒词 | 断流期间把语音唤醒应用的 `RECORD_AUDIO` / `RECORD_AUDIO_HOTWORD` 设为 ignore（只改 package mode，改前写快照） | SoundTrigger 走的是独立的 DSP 通路。用户从不用小爱唤醒，所以直接禁止，比去管 SoundTrigger HAL 简单可靠 |
| USB 麦克风 | 用 USB 输入设备录音的应用，断流期间单独设 `RECORD_AUDIO` ignore | USB 音频 HAL 没有 mic mute |
| 绊线 | 订阅 `/dev/snd/controlC*` 的控件事件，只看 `TX_AIF*/VA_AIF*_CAP Mixer …` 和 `AMIC*_MIXER Switch` | tinymix 实测录音时这几个控件变为 On。只读，不改任何控件 |

**不做内核模块。** 内核层清零（ALSA/ASoC hook）在 LKM 模式下要跟着内核版本走，崩了就是整机重启，违背“极致稳定”。上面这套用的都是框架和 HAL 的正式接口，失败时最坏的结果是“没断开”，而不是“手机出问题”。

**放行策略：**

- 电话：`MODE_IN_CALL` / `MODE_CALL_REDIRECT` 放行；`MODE_RINGTONE`、`MODE_CALL_SCREENING` 保持断开。挂断（模式回到 NORMAL）立即断开。
- 网络通话：`MODE_IN_COMMUNICATION` / `MODE_COMMUNICATION_REDIRECT`，并且白名单应用满足下面任一条件才放行：正在录音（没被系统 silenced），或者持有麦克风类型的前台服务。录音和前台服务都停了以后保持 1.5 s（通话中切换路由会短暂停掉再开）；模式回到 NORMAL 立即断开。
  - 为什么要看前台服务：实机日志（v1.1.1）显示，微信一拨号就设置通信模式、启动麦克风前台服务（`FOREGROUND_SERVICE_TYPE_MICROPHONE`），但要等对方接听才打开录音。在这之前它会先查系统静音，并在界面上提示“麦克风处于静音状态”。只看录音的话，拨号和响铃阶段麦克风一直是静音的。Android 14 起应用在后台用麦克风必须声明这种前台服务，所以它就是“这个应用正在打电话”的信号。播放语音消息不会启动麦克风前台服务，因此听筒播放语音时不会放行。
  - 前台服务从 `IProcessObserver.onForegroundServicesChanged(pid, uid, types)` 得到。辅助进程只读参数里开头的三个 int，交易码取自框架自己的 `IProcessObserver$Stub`。读不到时（接口变了）退回只看录音，并在启动日志里写 `fgs_cb=0`。辅助进程启动前就已经存在的前台服务看不到：开启断流时已经在通话中，要等对方的录音开始才放行。
  - 诊断：如果一次通信模式期间始终没有放行，日志会留一行 `mic: communication mode ended, no allowed call app was seen in it`。
- 语音输入法：白名单输入法录音时放行，停止后保持 1 s；一次连续听写最多 `MIC_IME_MAX_S` 秒，超过后保持断开，直到它停止录音。输入法在 `onWindowHidden` 时就停录，收起键盘麦克风就断开。audio_input 不需要改代码：放行在几十毫秒内完成，开头最多丢掉一两帧。
- 助手听写：Assistant 和语音输入法走同一条规则（同在 `MIC_IME_APPS`），不另设“面板可见即放行”。判断依据是它的录音流，面板开着但没在听、误触后已经停录，都不会开着麦克风；也不需要应用来通知模块，应用崩溃时录音流消失，窗口照样关上。锁屏时不录音由 Assistant 自己保证。
- 配置迁移：`config.conf` 首次启动时写出全部键，升级时保留，所以改默认值到不了已有的安装。`config::REVISION` 每加一，`Config::migrate` 就补一步，守护进程启动时执行一次，已执行到的版本记在 `config.rev`。只改仍等于旧默认值的项；用户升级后再改回去，不会被重新覆盖。
- 本模块的录音：不放行。断流的意思就是“现在谁都别听”。
- 应用匹配用 appId（`uid % 100000`），分身（user 999）和其他用户里的同一个应用都能匹配。包名从 `/data/system/packages.list` 解析成 appId。按包名匹配，所以国内版和 Google Play 版微信（都是 `com.tencent.mm`）一样处理。应用重装后 uid 会变：packages.list 一有变化，下一次出现新录音、麦克风前台服务或模式切换时就重新解析，不需要重开断流。

**为什么守护进程写进 recctl。** recctl 本来就是常驻 root 进程，有 socket、状态推送和日志，只是在主线程之外多一个 `mic` 线程：阻塞在 `poll()` 里，等辅助进程的输出、ALSA 控件事件和控制命令，没有周期定时器。只有放行保持期、重启退避这类一次性计时。

**为什么还要一个 Java 辅助进程。** 录音配置回调（`IRecordingConfigDispatcher`）、音频模式回调（`IAudioModeDispatcher`）和 AppOps 用户限制都只在 Java 框架里。辅助进程用 `app_process` 运行 `lib/micbridge.dex`，**只在断流开启时存在**（一个最小的 Java 进程，平时阻塞在 binder 驱动里；内存占用请实机用 `dumpsys meminfo recctl_mic` 确认）。它不做决策，只做三件事：上报状态（模式、HAL 静音状态、当前录音列表、持有麦克风前台服务的 uid）、执行 `mute` / `lock` 命令、在退出时善后。回调用原始 `Binder` 对象接收（`attachInterface(null, descriptor)` 再经 `Stub.asInterface` 包装），任何一次回调都只触发一次完整的状态重读，不依赖回调参数的格式，所以框架小版本变动不影响它。

协议是按行的文本：

```
→ mute 0|1   lock 0|1   sync   quit
← ready sdk=… mode_cb=… fgs_cb=… op=…
← st <mode> <hal_muted> <uid,source,silenced,device,session,pkg>… m:<uid>…
← muted <请求值> <HAL 结果>   （mute 命令的回执；状态行和回执由同一把锁串行化）
← locked 0|1  /  locked err …
← log …  /  err …
```

`muted` 回执用来区分“命令之前采样的旧状态”和“命令之后 HAL 真的没静音”：有未回执的 mute 命令时，状态行里的静音位不用于判断；HAL 连续 3 次回报未静音才告警。

### 失败时放开（fail-open）

| 情况 | 结果 |
|---|---|
| recctl 退出或崩溃 | 辅助进程的 stdin 读到 EOF / stdout 写入 EPIPE（启动时忽略 SIGPIPE）→ 解锁、取消静音、退出 |
| 辅助进程崩溃 | AppOps 锁随进程消失。1 s、3 s 后重启；60 s 内 3 次就进入 `fail`，并启动一次性进程执行取消静音 |
| 辅助进程卡死 | 关闭时等 3 s，杀掉后同样执行一次性取消静音 |
| 关闭断流 | 解锁 → 取消静音 → 还原 AppOps 快照 |
| 重启手机 | 框架里的 FromApi 静音和用户限制都不持久，自动复位；断流开关在 `/data/adb/recctl/mic_shield`，守护进程启动后重新生效 |
| 卸载模块 | 按快照还原 AppOps（系统未启动时写一个一次性的 `service.d` 脚本，开机完成后执行并自删） |

`service.sh` 现在是一个守护循环：`recctl daemon` 返回 0（quit）就结束，返回 75（`recctl restart`）立即重启，其他退出码 2 s 后重启，启动后 60 s 内连续崩溃 3 次就放弃。它不再等 `sys.boot_completed`：断流开启时，音频服务一注册就会静音，比应用和语音服务启动更早。录音本身仍然等开机完成和存储解锁。

### 功耗

- 断流关闭：没有辅助进程，`mic` 线程阻塞在 `poll()`，和以前一样零唤醒。
- 断流开启、没人录音：辅助进程和 `mic` 线程都阻塞着。HAL 静音本身不打开任何采集通路，不增加 DSP 负载。
- 有应用试图录音：每次录音开始/结束各一次回调和一行状态，毫秒级处理。
- 绊线：ALSA 控件事件只在通路切换时产生，平时没有。
