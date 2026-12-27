# RecCtl：KernelSU Next 低功耗人声录音模块

这是一个 root 原生守护进程，常驻后台，只把说话的部分录下来：

- **AAudio 批量采集**：大缓冲，每 600 ms 醒一次，把缓冲读空后继续睡，不用回调线程，也不做阻塞读。
- **TEN VAD 检测人声**：先用能量门控，再用迟滞双阈值，前后各留缓冲，保证句首、句尾和说话中间的停顿不被切掉。
- **Opus 编码**：16 kHz 单声道 SILK，20 kbps，大约每小时人声 9 MB。
- **时间戳索引**：每个 `.opus` 都有一个同名 `.jsonl`，记录每一段话的真实时间，方便交给 AI 转写和总结时引用“14:23 说了什么”。
- **麦克风断流**：在 Audio HAL 层把麦克风采集清零，系统自带组件也听不到；外放不受影响。电话、微信/QQ 通话、语音输入法和 Assistant 听写自动放行，结束后立即断开。

目标机型是小米 13（fuxi / SM8550）· HyperOS 3（Android 16）· KernelSU Next，Android 12+ 的 arm64 设备理论上都能用。逐条设计取舍见 [docs/DESIGN.md](docs/DESIGN.md)。

> ⚠️ 录制他人谈话前，请先了解当地法律。部分地区要求对方知情或同意。

## 特性

- **空闲时零唤醒**：守护进程阻塞在 `poll()` 里，没有定时器。实测空闲 RSS 约 3 MB。
- **录音时约 1.6 次/秒唤醒**：线程绑在 A510 小核，静音段在门控阶段就跳过推理，也不调用编码器。磁盘约每分钟写一次，静音时不写。
- **只存人声**：段与段之间垫 300 ms 静音，避免 ASR 把相隔半小时的两句话拼成一句。文件按 60 分钟、22 MB、15 分钟无人声或本地零点自动切分。
- **断电安全**：已写盘的部分随时都能播放。下次开始录音前，会自动修复上次遗留的 `.part` 文件。
- **不假装在录**：输入被系统静音（通话占用、麦克风断流）时，会立即标记 `silenced` 并推送状态；麦克风断开时自动退避重连。
- **守卫**：电量低（且未充电）、存储不足、达到最长时长、模块被停用时自动停止；电池过热时自动暂停，降温后继续；Assistant 打开麦克风断流时自动暂停，解除后继续。
- **状态可见**：KernelSU 管理器里本模块的描述行实时显示状态。状态变化时还会给 Assistant 发广播。
- **麦克风断流**：Audio HAL 层静音 + AppOps 锁，详见下文「麦克风断流」。断流期间本模块的录音自动暂停。
- **零系统修改**：`skip_mount`，不挂载 overlay，所有文件都在 `/data/adb`。

## 安装

1. 下载刷机包，在 KernelSU Next 管理器中安装，然后重启：
   - Releases：下载 `recctl-v*.zip`；
   - [Actions](../../actions)：某次运行的产物 `recctl-v*-flashable`，下载得到的 zip **本身就是刷机包**，直接安装，不要解压。
2. 开机并**解锁一次屏幕**后（内部存储要解锁后才能写），守护进程就在后台待命了。
   - 升级时请**完整重启**（长按电源键 → 重启）。软重启、重启系统界面都不会结束正在运行的 root 守护进程，旧版本会继续运行。没重启也没关系：`recctl restart`、`recctl mic on` 发现旧版守护进程空闲时会自动换成新版；它正在录音时只提示，不打断录音。
3. 开始和停止录音，任选一种方式：
   - KernelSU 管理器 → 本模块 → 「执行」（切换开始/停止）
   - root shell：`/data/adb/modules/recctl/bin/recctl start`
   - Assistant 磁贴（下一步集成）

在 Termux 等 root shell 里用，可以先设个别名：

```sh
alias recctl='su -c /data/adb/modules/recctl/bin/recctl'
```

## 第一次使用：实机自检（强烈建议）

不同 ROM 对 root 录音的处理可能不一样，先花两分钟确认：

```sh
recctl probe 10 --wav /sdcard/probe.wav
```

`probe` 会用和录音完全相同的方式打开麦克风，采集 10 秒，然后报告：

| 字段 | 含义 |
|---|---|
| `open=OK` | AAudio 流成功打开 |
| `stream=` | 实际参数：`rate`/`ch` 应为 16000/1；`perf`（power_saving 或 none 都正常）；`hw_rate`/`hw_ch`（硬件实际采样率，API 34+）；`mmap` |
| `frames=… expected=… (100%)` | 实际拿到的采样数。远低于 100% 表示流被节流或断开 |
| `level_avg_dbfs` / `zero_hops` | 平均电平，以及全零帧的比例。全零说明被系统静音了 |
| `verdict=` | 结论 |

建议都看一下：

1. 听一下 `/sdcard/probe.wav` 是不是正常的人声。
2. 录音时状态栏有没有出现**绿色麦克风指示**。root 录音大概率**不会**出现，所以要靠 KernelSU 模块描述和 Assistant 磁贴确认是否在录。
3. 有没有 SELinux 拒绝：`dmesg | grep avc | grep -i audio`。
4. 换不同的预设各试一次，听效果：`recctl set PRESET unprocessed`，然后再跑 `recctl probe`。

### 功耗实测方法

- **平均电流**：息屏静置，记录 `/sys/class/power_supply/battery/charge_counter`（单位 µAh）在 1 小时前后的差值。先测 1 小时不录音作为基线，再测 1 小时录音，两者之差就是录音的增量。
- **守护进程 CPU**：`P=$(cat /dev/recctl/daemon.pid); cat /proc/$P/stat`，取第 14、15 列（utime、stime，单位 10 ms），看一段时间内的增量。
- **唤醒次数**：`grep voluntary /proc/$P/task/*/status`，看一段时间内的增量（recorder 线程每秒约 1.6 次）。
- **小核上的处理速度**：`taskset 7 recctl encode 某段16k单声道.wav /data/local/tmp/enc`，输出里的「× 实时」就是在 A510 上的实时倍数。

## 麦克风断流

HyperOS 关掉了 AOSP 的麦克风隐私开关（`config_supportsMicToggle=false`），`cmd sensor_privacy` 在小米 13 上什么都不做。这里改走 HAL 层：

- **断开**：通过 AudioService 让 Audio HAL 静音麦克风。高通 HAL 会把每条正在采集的流（含通话上行）在 DSP 里置零，实测录到的是全 0。再用 AppOps 的 `OP_MUTE_MICROPHONE` 用户限制把静音锁住，任何应用（包括系统组件）都取消不了。外放、通知音、媒体播放完全不受影响。
- **自动放行**：
  - 电话接通（`MODE_IN_CALL`）时放行，挂断立即断开；响铃期间保持断开。
  - 微信 / QQ / TIM 通话：在通信模式下，只要这些应用在录音或持有麦克风前台服务就放行。微信一拨号就会启动这个服务，所以拨号、响铃阶段就已经放行，不会提示“麦克风处于静音状态”。挂断后 1.5 秒内断开。发语音消息、用听筒听语音消息都不放行。
  - 语音输入法（audio_input、fcitx5）录音时放行，停止后 1 秒断开；连续听写最长 3 分钟（`MIC_IME_MAX_S`），之后保持断开，直到输入法停止录音再重新计时。
  - Assistant 听你说话时按同一规则放行（1.1.3 起）：只在它真正录音的那几秒放行，面板开着不录音不算；锁屏时它自己不会录音。放行是整机的取消静音，这几秒里其他正在录音的应用能不能录到，由系统的并发录音规则决定。
  - 本模块自己的录音不放行，断流期间保持暂停。
- **补漏**：
  - MMAP（低延迟）录音流在静音之后才打开时，HAL 不会自动静音它。所以每出现一条新录音都会重新下发一次静音。
  - 语音唤醒应用（默认小爱的 `com.miui.voicetrigger`、`com.miui.voiceassist`）断流期间禁止录音（AppOps），关闭断流时还原。
  - USB 麦克风不经过高通 HAL，断流期间对正在用它录音的应用单独禁止录音。
  - codec 绊线：订阅 ALSA 控件事件（只读）。如果 codec 采集通路打开了，Android 却看不到任何录音，就记一次警告。
- **失败时放开**：辅助进程（`app_process` 运行的 `lib/micbridge.dex`，只在断流开启时存在）退出时会先取消静音；AppOps 锁跟着它的进程一起消失；60 秒内崩溃 3 次就停止尝试，并单独执行一次取消静音，状态显示「⚠ 未生效」。框架里不留任何持久状态，重启后自动复位。
- **开关**：Assistant 的隐私磁贴，或 `recctl mic on|off`。状态保存在 `/data/adb/recctl/mic_shield`，重启后继续生效。开机时守护进程不等开机完成就启动，音频服务一出现就静音。

自检：开启断流后执行 `recctl mic probe`，`muted` 应为 1；用任意录音应用录一段，应该是完全静音；`recctl log` 里会看到 `kept closed for …`。

## 命令

| 命令 | 说明 |
|---|---|
| `recctl start` / `stop` / `toggle` | 开始、停止、切换。守护进程没在运行时，`start` 会先把它拉起来 |
| `recctl pause` / `resume` | 暂停（会关闭麦克风，比继续录省电）、继续。暂停时执行 `start` 等同于 `resume` |
| `recctl mark [备注]` | 在当前时间点打一个标记，写入 `.jsonl` |
| `recctl status [--kv\|--json]` | 查看状态 |
| `recctl recheck` | 立即重新检查守卫（麦克风断流、温度等） |
| `recctl mic on` / `off` / `status` [`--kv`] | 开启、关闭、查看麦克风断流。`on` 等到真正静音后才返回 |
| `recctl mic sync` / `probe` | 让辅助进程立刻重新上报状态 / 诊断：音频模式、HAL 静音状态、正在录音的应用 |
| `recctl mic restore-appops` | 撤销断流改过的 AppOps（平时自动；卸载时用） |
| `recctl config` / `config help` | 列出全部配置 / 查看每项的说明 |
| `recctl get KEY` / `set KEY VALUE` | 读取、修改配置。守护进程运行时会即时同步 |
| `recctl reload` | 重新载入手动编辑过的 `config.conf`（也可以向守护进程发 SIGHUP） |
| `recctl list [N]` | 最近 N 个录音文件，附时长和大小 |
| `recctl recover [目录]` / `repair 文件` | 手动修复 `.part` 文件 |
| `recctl probe [秒] [--wav 文件]` | 实机自检 |
| `recctl encode in.wav 输出目录` | 用完整流水线处理一个 WAV，可用于调参，或者对已有录音做去静音压缩 |
| `recctl segments in.wav [--raw]` / `vad in.wav` | 打印检测到的人声段 / 逐 16 ms 的语音概率 |
| `recctl log [N]` | 最近 N 行日志（只记状态变化和错误） |
| `recctl restart` / `quit` | 重启或退出守护进程（都会先停止录音） |
| `recctl version` | 版本，以及 TEN VAD 是否可用 |

退出码：0 成功，1 失败（原因打印在 stderr），2 用法错误，3 守护进程未运行。

## 配置

配置文件在 `/data/adb/recctl/config.conf`，格式是 `KEY=VALUE`，首次启动时会生成带注释的默认配置。用 `recctl set` 修改会经过校验；如果手动编辑，改完执行 `recctl reload`。标了「即时」的项在录音中也会立即生效，其余的从下次开始录音时生效。

| 配置项 | 默认 | 说明 |
|---|---|---|
| `PRESET` | `voice_recognition` | 输入预设：`voice_recognition` / `unprocessed` / `generic` / `camcorder` / `voice_communication` / `voice_performance` |
| `BUFFER_MS` / `WAKE_MS` | 2000 / 600 | 采集缓冲 / 唤醒间隔（实际取 ≤ 缓冲的 1/3） |
| `VAD` | `tenvad` | `tenvad` / `energy`（能量检测）/ `continuous`（全录，开启 DTX） |
| `VAD_START` / `VAD_END` | 0.55 / 0.35 | 进入 / 退出人声的阈值 |
| `MIN_SPEECH_MS` / `PRE_ROLL_MS` / `HANGOVER_MS` | 192 / 500 / 1500 | 最短人声 / 句首缓冲 / 句尾保持 |
| `GATE_DBFS` | −55 | 低于这个电平跳过 VAD 推理（0 = 关闭） |
| `BITRATE_KBPS` / `COMPLEXITY` / `FRAME_MS` | 20 / 3 / 60 | Opus 码率 / 复杂度 / 帧长 |
| `GAP_MS` | 300 | 段间静音垫片 |
| `OUT_DIR` | `/data/media/0/Recordings/RecCtl` | 保存位置。只想让 root 看到，可以设为 `/data/adb/recctl/recordings` |
| `NOMEDIA` | 1 | 放 `.nomedia`，防止音乐播放器扫描到录音 |
| `SPLIT_SILENCE_MIN` / `MAX_FILE_MIN` / `MAX_FILE_MB` | 15 / 60 / 22 | 文件切分条件：多长时间无人声 / 单文件最长音频时长 / 单文件最大体积 |
| `FLUSH_S` | 60 | 最长多久写一次盘 |
| `RETAIN_DAYS` | 0 | 自动删除多少天前的日期文件夹（0 = 永不删除） |
| `MIN_BATTERY` | 10 | 未充电且电量低于此值时停止（即时） |
| `MAX_TEMP_C` | 43 | 电池温度超过此值时暂停，降到 −3 °C 后继续（即时） |
| `MIN_FREE_MB` | 500 | 剩余空间不足时停止（即时） |
| `MAX_HOURS` | 12 | 单次录音最长小时数，0 = 不限（即时） |
| `PAUSE_ON_MIC_BLOCK` | 1 | 麦克风断流期间暂停录音（即时） |
| `MIC_CALL_APPS` | `com.tencent.mm,com.tencent.mobileqq,com.tencent.tim` | 通信模式下录音时放行的应用（即时） |
| `MIC_IME_APPS` | `io.github.capsopasme.audioinput,org.fcitx.fcitx5.android,io.github.capsopasme.assistant` | 录音时放行的语音输入法和助手（即时）。从旧版升级时，没改过的旧默认值会自动补上助手，改过的列表保持不动 |
| `MIC_IME_MAX_S` | 180 | 输入法连续放行的最长秒数（即时） |
| `MIC_DENY_APPS` | `com.miui.voicetrigger,com.miui.voiceassist` | 断流期间禁止录音的语音唤醒应用（即时） |
| `MIC_TRIPWIRE` | 1 | codec 绊线（只读 ALSA 控件事件）（即时） |
| `NOTIFY` | 1 | 状态变化时给 Assistant 发广播（即时） |
| `AUTOSTART` | 0 | 开机后自动开始录音（会等首次解锁）（即时） |
| `CPU` / `NICE` | `little` / 10 | 守护进程绑定的核、nice 值（`recctl restart` 后生效） |

## 输出格式

```
/sdcard/Recordings/RecCtl/
├── .nomedia
└── 2026-12-08/
    ├── 20261208_140211.opus        Ogg Opus，只含人声，段与段之间约 300 ms 静音
    ├── 20261208_140211.jsonl       逐段时间索引
    └── 20261208_153002.opus.part   正在写入的文件（停止后改名）
```

`.jsonl` 每行一条记录：

```json
{"type":"file","v":1,"recctl":"1.0.0","session":"20261208_140200","start":"2026-12-08T14:02:11.320+08:00","rate":16000,"bitrate":20000,"frame_ms":60,"complexity":3,"pre_skip":312,"vad":"tenvad 2.1.0","gap_ms":300,"capture":{…}}
{"type":"speech","seq":1,"wall_start":"2026-12-08T14:02:11.320+08:00","wall_end":"2026-12-08T14:03:05.840+08:00","audio_start_ms":0,"audio_end_ms":54520,"gap_before_ms":null,"avg_prob":0.82,"peak_dbfs":-14.1}
{"type":"mark","wall":"2026-12-08T14:20:40.000+08:00","audio_ms":412000,"note":"开会"}
{"type":"event","wall":"2026-12-08T14:31:02.100+08:00","kind":"silenced","detail":"all_zero_samples"}
{"type":"end","wall":"2026-12-08T15:30:00.000+08:00","reason":"user","audio_ms":1830000,"segments":87}
```

| 记录 | 字段 |
|---|---|
| `file` | 文件头：编码参数、`pre_skip`、VAD、采集参数（`capture.source` 里有流的实际信息） |
| `speech` | 一段人声。`wall_start`/`wall_end` 是真实时间；`audio_start_ms`/`audio_end_ms` 是在 `.opus` 里的位置；`gap_before_ms` 是和上一段之间真实间隔了多久（每个文件第一段为 null）；`continued:1` 表示接着上一个文件里没说完的那句 |
| `mark` | 手动标记，`audio_ms` 是标记时 `.opus` 的位置 |
| `event` | `start` `stop` `paused` `resumed` `silenced` `restored` `disconnected` `reconnected` |
| `end` | 正常收尾：停止原因、音频总时长、段数 |
| `recovered` | 这个文件是从断电或崩溃中修复的 |

**交给 AI 用**：Gemini 这类多模态模型可以直接上传 `.opus` 和 `.jsonl`，并提示“按 jsonl 的 wall 时间引用时间点”。Whisper、SenseVoice 等 ASR 输出的时间戳是音频内偏移，用 `.jsonl` 里的 `audio_start_ms → wall_start` 换算成真实时间即可。需要 WAV 时：`ffmpeg -i x.opus -ar 16000 x.wav`。

## 与 Assistant 集成（协议）

**控制**：用 `su -c /data/adb/modules/recctl/bin/recctl <命令>`，根据退出码和输出判断结果。

- 磁贴只发明确的 `start` / `stop`，不要发 `toggle`。`start` 失败时 stderr 里有原因，例如“麦克风已断流，请先在 Assistant 中恢复”。
- 麦克风断流：`recctl mic on --kv` / `mic off --kv`，返回的就是状态块（见下表 `mic*` 键）。`on` 成功表示 HAL 已经静音；失败时退出码 1、stderr 有原因。旧版 PrivacyGuard 的标志 `/data/adb/assistant/privacy/mic` 会在第一次启动时迁移过来并删除。
- 读状态：`recctl status --kv`（格式和广播一样）或 `--json`。

**状态推送**：只在状态变化时发：

```
cmd activity broadcast --user 0 -n io.github.capsopasme.assistant/.record.RecordStateReceiver \
    -a io.github.capsopasme.assistant.action.RECCTL_STATE -f 0x10000000 --es status "<key=value 多行>"
```

接收方建议和 ChargeStateReceiver 一样用 signature 权限保护：

```xml
<permission android:name="io.github.capsopasme.assistant.permission.RECCTL_STATE" android:protectionLevel="signature" />
<receiver android:name=".record.RecordStateReceiver" android:exported="true"
    android:permission="io.github.capsopasme.assistant.permission.RECCTL_STATE">
    <intent-filter><action android:name="io.github.capsopasme.assistant.action.RECCTL_STATE" /></intent-filter>
</receiver>
```

状态块的键：

| 键 | 含义 |
|---|---|
| `v` | 协议版本（1） |
| `daemon` | 1 = 守护进程在运行；守护进程退出前最后一次推送为 0 |
| `state` | `idle` / `starting` / `recording` / `paused` |
| `sub` | 录音中的子状态：空 / `silenced`（输入全零）/ `reconnecting` |
| `reason` | 暂停原因，或上次停止的原因：`user` `thermal` `privacy` `battery` `storage` `storage_error` `max_hours` `disabled` `open_error` `error` `quit` |
| `warn` | 给人看的提示，可能为空 |
| `started` / `started_ms` | 本次录音的开始时间（ISO 格式 / epoch 毫秒）。磁贴上的计时可以只在控制中心展开时本地计算 |
| `elapsed_s` | 已录时长（基于 CLOCK_BOOTTIME，含休眠时间） |
| `speech_s` `segments` `files` `bytes` `marks` | 本次录音的累计值（推送时的快照，不会每秒推） |
| `file` | 当前文件的路径（写入时磁盘上的文件名多一个 `.part`） |
| `mic_proto` | 麦克风断流协议版本（1）。没有这个键说明模块版本过旧 |
| `mic_shield` | 1 = 用户开启了断流 |
| `mic` | `off` / `starting` / `closed`（已断开）/ `open`（放行中）/ `fail`（未生效） |
| `mic_why` | 放行原因：`call` / `voip:<包名>` / `ime:<包名>` |
| `mic_bridge` `mic_tripwire` `mic_warn` | 辅助进程状态 / 绊线是否在工作 / 给人看的提示 |
| `mic_blocked_n` `mic_hidden_n` | 断流期间拦下的录音次数 / 绊线发现的“系统看不到的采集”次数 |
| `out_dir` `vad` `preset` `xruns` `mic_blocked` `autostart` `version` `ts` | 其他 |

## 构建

```sh
scripts/fetch-deps.sh                       # libopus v1.6.1 和 TEN VAD，都锁定 commit 并校验 sha256
scripts/build-opus.sh host                  # 主机测试用
OPUS_LIB_DIR=$PWD/deps/opus/build-host cargo test --release
python3 scripts/eval-vad.py target/release/recctl deps/ten-vad/testset   # 需要 RECCTL_TENVAD 和 libc++1

ANDROID_NDK_HOME=… ANDROID_SDK_ROOT=… scripts/build-android.sh # NDK r28c + SDK（platform、build-tools）→ dist/recctl-v1.1.1.zip
```

GitHub Actions（`.github/workflows/build.yml`）会依次跑主机测试、TEN VAD 测试集准确率门槛和 ffmpeg 解码检查，然后构建 arm64 刷机包（检查 16 KB 页对齐）。推送 `v*` 标签时会自动发布 Release。

麦克风断流的辅助进程（`bridge/`，Java，只用反射调用框架）由 `scripts/build-bridge.sh` 编译成 `micbridge.dex`。主机测试里用一个 Python 脚本模拟它（`RECCTL_BRIDGE_CMD`），完整走一遍“开启 → 来电放行 → 挂断 → 微信通话 → 输入法 → 辅助进程崩溃恢复 → 关闭”。

不依赖任何第三方 Rust crate：libopus 静态链接，AAudio、TEN VAD、libbinder_ndk 都在运行时用 `dlopen` 加载，所以整个程序能在 Linux 主机上编译和测试。主机上用 WAV 代替麦克风：设置 `RECCTL_TEST_WAV`，`tests/daemon.rs` 就是这样做端到端测试的。

## 已知限制

- root 录音大概率**没有状态栏绿点**（原因见 DESIGN.md）。请留意模块描述、磁贴，以及 `MAX_HOURS` 兜底。
- 通话或其他高优先级录音会让本模块的输入变成全零：会记为 `silenced` 事件，对方释放麦克风后自动恢复。
- 在管理器里停用或卸载模块后，正在进行的录音最迟 60 秒内停止，文件会正常收尾。
- 每次开机后要先解锁一次屏幕，内部存储才可写。`AUTOSTART=1` 会自动等到解锁。
- 卸载模块会删除 `/data/adb/recctl`（配置和日志），**保留录音文件**。断流改过的 AppOps 会在卸载后的那次开机完成时还原。
- 麦克风断流管不到不经过 Audio HAL 的采集（例如直接打开 ALSA 设备的 root 进程）。绊线只能发现并记录这种情况，不能阻止。
- 在管理器里停用（而不是卸载）模块后，断流随之失效；语音唤醒应用的录音禁止会保留到重新启用并关闭断流为止。

## 许可证

本项目使用 MIT 许可证。第三方组件：libopus（BSD-3-Clause）；TEN VAD（Apache-2.0 附加条款：不得用于和 Agora 竞争的服务，个人使用不受影响）。各自的许可证文件随刷机包放在 `licenses/` 目录。Powered by ten-vad.
