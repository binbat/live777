# livehal

libcamera / V4L2 / RDK X5 原生采集与编码管线的架构和构建指南。

`livehal` 是 Hardware Abstraction Layer（硬件抽象层）crate，封装了 `native-pipeline` C++ pipeline。它向 `liveion` 暴露安全的 Rust API（`NativePipeline`），同时将所有 FFI 细节保持在 crate 内部。

## 架构

```
┌──────────────────────────────────────────────────────────┐
│ liveion（RTP / WHEP / 源管理器）                          │
│                                                          │
│  NativeSource（统一薄封装层）                             │
│         │                                                │
│         ▼                                                │
│  NativeEncodedSource                                     │
│    webrtc-rs H264Payloader / Packetizer                  │
│    → MediaPacket::RtpPacket(Arc<Packet>)                 │
│    → inject_rtp（无 marshal/unmarshal 往返）              │
│         │                                                │
│  RTCP PLI → request_keyframe()                           │
│         │                                                │
│─────────│─ 可选依赖边界 ──────────────────────────────────│
│         ▼                                                │
│ livehal（原生后端 crate）                                 │
│                                                          │
│  NativePipeline（安全 Rust 封装）                         │
│         │                                                │
│         ▼  crate-private FFI                             │
│  native_ffi.rs  →  source_pipeline_ffi.h                 │
│         │                                                │
│         ▼                                                │
│ C++（native-pipeline）                                    │
│                                                          │
│  SourcePipeline                                          │
│    ├─ CaptureBackend  →  RawFrame（C++ 内部）             │
│    └─ EncoderBackend  →  EncodedPacket                   │
│                              │                           │
│                              ▼  FFI 回调                  │
│  on_encoded_packet()  ← EncodedPacketFFI                 │
│         │                                                │
│         ▼  数据立即拷贝 → mpsc 通道                       │
│  EncodedPacket → liveion NativeEncodedSource             │
└──────────────────────────────────────────────────────────┘
```

- **RawFrame** 仅在 C++ 内部使用，不会跨越 FFI 边界。
- **EncodedPacket** 通过 `livehal` 内的纯 C 回调跨越 FFI；数据会被立即拷贝，并通过 mpsc 通道发送给 `liveion`。
- 所有 FFI 细节在 `livehal` 内部都是 crate-private 的；`liveion` 只能通过通道看到 `EncodedPacket`。
- **原生源的 RTP 路径**：`EncodedPacket` → webrtc-rs `H264Payloader` / `Packetizer` → `MediaPacket::RtpPacket(Arc<Packet>)` → `track.inject_rtp`。这避免了其他源所使用的 `Packet` → bytes → `Packet::unmarshal` 往返。
- `MediaPacket::Rtp { data }` 字节路径仍由 `rtp_listener` / `rtsp_source` / `sdp_source` 使用。
- **DMA-BUF 零拷贝**：已在通用 V4L2 → RKMPP、树莓派（libcamera / 通用 V4L2 → V4L2 M2M）与全志 A733（V4L2 NV12M → cedar VE）上实现。采集和编码同时设 `prefer_dmabuf = true` 时，采集侧把每帧的 DMA-BUF 直接交给编码器入队——整帧不再经过 CPU 拷贝。缓冲区所有权是显式的：从出队到该帧编码完成期间缓冲区归编码器所有，待硬件读取完毕后才 requeue 回去（延迟 requeue 释放契约，摄像头不可能在编码中途覆盖缓冲区）。导出或导入失败（或帧布局无法被编码器导入）时回退 CPU 拷贝路径。cedar 后端把 NV12M 两个平面分别映射进 VE 的 IOVA 空间（`VideoEncoderGetVeIommuAddr`，每个采集缓冲区映射一次并缓存）；刻意不用 SDK 的 `nShareBufFd` 快捷路径——它从亮度地址加固定偏移推导色度地址、假定单个连续 dma-buf，而 VIN 导出的两个平面是两个独立 dma-buf。RDK 后端尚未实现 DMA-BUF 导入（`encoder_rdk.cpp` 会拒绝 `BufferKind::DmaBuf`），该路径仍以 CPU 拷贝为默认。

## 配置

源配置在 `conf/live777.toml` 中按 stream 划分，写在 `[[stream.<name>.sources]]` 下。
`[stream]` 下的每个键就是 stream 名称；每个 stream 可以选配一个
DataChannel <-> UDP 通道。每个 stream 同时只能运行**一个**源——源注册表以流名为键，
因此请为每个流只配置一个源。

### 预注册流与按需源（on-demand） {#provisioned-streams}

每个 `[stream.<name>]` 条目都是"预注册"（provisioned）的：流在启动时即注册，
即使空闲也始终出现在 API 和 Dashboard 中，不受自动回收策略影响
（orphan reaper、`auto_delete_whip` / `auto_delete_whep`），
也不能通过 admin API 创建或删除（`POST` / `DELETE /api/streams/<name>` 返回 409）。

预注册流是永久的，但其媒体面仍跟随推流生命周期：

- WHIP 推流端正常离开时，流会被**重置为待机**：其订阅者全部断线
  （WHEP 无法重协商 track，观众需重新订阅），并触发一对 reason 为
  `reset` 的 `stream-deleted` + `stream-created` hook。常驻源会重启；
  on-demand 源保持停止直到下一个订阅者到来。
- 配置源运行期间 WHIP 推流端无法挂载（反之亦然）——否则两个推流方的
  track 会混入所有订阅者，该推流请求返回 409。

默认情况下，流的源在服务器启动时无条件启动。设置 `on_demand = true` 后，
源只在有人观看时运行——摄像头 / 编码器 / RTSP 拉流在第一个订阅者
（WHEP、cascade push 或 RTSP 拉流）到来时才启动，在最后一个订阅者离开后停止：

```toml
[stream.cam1]
on_demand = true
# 最后一个订阅者离开后停止源的宽限时间（毫秒，默认 10000）
on_demand_close_after_ms = 10000
# 第一个订阅者等待源就绪的最长时间，超时后订阅请求失败（毫秒，默认 10000）
on_demand_start_timeout_ms = 10000

[[stream.cam1.sources]]
url = "rtsp://192.168.1.100:554/stream"
```

在源启动进行期间到达的订阅者会等待启动完成（以及彼此），而不是拿到一个
不含 track 的应答；若源在 `on_demand_start_timeout_ms` 内未就绪，订阅请求
失败，客户端可重试。源的启停会以 `virtual-source` 会话 ID 发出
`PublishStarted` / `PublishStopped` 事件，同时驱动录制
（`recorder.auto_streams`）和 `on_publish_started` / `on_publish_stopped` 钩子。

WHEP URL 源的有效源就绪等待时间至少为 `35000ms`，即使
`on_demand_start_timeout_ms` 配得更低也是如此。这样冷启动的上游
WHEP/on-demand 源可以完成 HTTP setup 超时预算并送出第一包媒体。

on-demand 流在空闲时 Dashboard 显示 `standby` 徽标，源运行时显示
`on-demand`；其他预注册流显示 `config` 徽标。

### 基于 URL 的方式（非原生：RTSP / SDP / RTP）

```toml
[stream.rtsp-cam]
[[stream.rtsp-cam.sources]]
url = "rtsp://192.168.1.100:554/stream"
```

当 SDP 文件源的连接地址是组播组时（例如 `c=IN IP4 230.1.1.1`），
源会在每个媒体端口上加入该组播组，而不仅仅是绑定端口——无人机、
机器人相机等常开组播发送端可以直接接入 live777；配合
`on_demand = true` 时，只有存在观看者期间才保持组成员关系：

```toml
[stream.robot-cam]
on_demand = true

[[stream.robot-cam.sources]]
url = "/etc/live777/robot-cam.sdp"   # c=IN IP4 230.1.1.1, m=video 1720 RTP/AVP 96
# 加入组播组使用的网卡：IPv4 组填 IPv4 地址，IPv6 组填网卡序号或名称
# （此项未配置时，取 SDP 地址自带的 `%zone`，如 `c=IN IP6 ff12::1%eth0`）。
# 不配置则由内核选择，只能收到默认路由网卡上的组播流量——链路本地
# IPv6 组（ff02::/16、ff12::/16）必须显式指定网卡。
multicast_interface = "192.168.123.11"
```

连接地址的 RFC 4566 后缀（`c=IN IP4 230.1.1.1/64`、`c=IN IP6 ff15::1/3`）
会被正确识别。接收 socket 设置了 `SO_REUSEADDR`，同一台主机上可以有
多个接收者同时收同一个 group:port（另一条流、监控工具）。绑定/加入
失败会先按退避重试若干次再判定源启动失败——但对于常开的（非
`on_demand`）组播流，仍应确保 live777 在网卡地址分配完成后再启动
（systemd：`After=network-online.target`），因为较长的 DHCP 延迟会
超过重试窗口。

::: warning
组播发送端保留内核默认的回环行为（`IP_MULTICAST_LOOP`），因此本源
也会收到同机发送端——包括 live777 自己的 `rtp://` 输出 target——
发往已加入 group:port 的流量。在同一台主机上把源和 target 指向同一
个 group:port（直接配置，或经 liveman 级联绕回本机）会让 live777
摄入自己的输出形成反馈回环；同机演示请使用不同的组播组或端口。
:::

### 结构化原生配置（libcamera / V4L2 / RDK / mock）

```toml
[stream.pi-cam]
[[stream.pi-cam.sources]]

[stream.pi-cam.sources.capture]
backend = "libcamera"
device = "0"
width = 640
height = 480
fps = 30
pixel_format = "yuv420"
# hflip = true           # 左右镜像；仅 libcamera（ISP 完成，零 CPU 开销）
# vflip = true           # 上下翻转；hflip + vflip = 旋转 180°

[stream.pi-cam.sources.encoder]
backend = "v4l2-m2m"
codec = "h264"
bitrate = 1_000_000
profile = "baseline"     # 也可以是 6 位十六进制 profile-level-id，如 "42001f"
level = "3.1"            # 当 profile 为名称时必填
gop = 60                 # 关键帧间隔（帧数）；0 = 仅按需出关键帧
                         # （PLI/FIR、新订阅者加入）——仅 v4l2-m2m
# bitrate_mode = "vbr"   # 仅 v4l2-m2m："vbr"（驱动默认）或 "cbr"；
                         # 注意 bcm2835-codec 固件会拒绝 CBR

[stream.pi-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

`pixel_format` 和 `codec` 值在启动时就会被校验（未知值会尽早报错）。`capture` + `encoder` 与 `url` 互斥，源类型由 `capture.backend` 推导（`device` 对 libcamera 是 camera ID，对 v4l2 是设备路径）。

`mock` 采集后端（`capture-mock` 特性）合成 NV12 帧，**无需连接摄像头**即可对硬件编码链路做
bring-up 和回归测试。它不打开任何设备（`device` 字段无需设置），只生成
NV12（`pixel_format` 必须是 `"nv12"`），可搭配任意编码后端。背景图案可通过
`pattern` 选择（命名沿用 gst `videotestsrc`）：`"smpte75"`（默认，75% SMPTE
彩条 —— 验证颜色/矩阵）、`"snow"`（全幅亮度白噪声，逐帧更新 —— 编码器
极限压力）、`"black"` / `"white"`（纯色帧 —— 空闲码率与关键帧下限）、
`"checkers"`（每帧移动一个像素的棋盘格 —— 锐度与亚像素运动）、
`"gradient"`（水平亮度渐变 —— 色带/量化）、`"zone-plate"`（围绕游动
中心的同心环，空间频率随半径升高 —— 经典的编码器测试图：环开始模糊的
半径即编码器的有效空间截止频率，中心移动同时考验运动估计；适合高帧率
质量检查）。所有图案都叠加同一组验证元素：
在画面边缘弹跳的白色方块（实际送达帧率肉眼可见）、底部 32 位二进制帧计数条
和左上角十进制帧号烧录（从解码画面可直接发现丢帧/重复帧）：

```toml
[stream.encoder-test]
[[stream.encoder-test.sources]]

[stream.encoder-test.sources.capture]
backend = "mock"         # 无需设备
width = 1280
height = 720
fps = 30
pixel_format = "nv12"
# pattern = "smpte75"    # smpte75（默认）/ snow / black / white /
                         # checkers / gradient / zone-plate

[stream.encoder-test.sources.encoder]
backend = "v4l2-m2m"     # 或 "rkmpp" / "cedar" / "rdk" / "axera"
codec = "h264"
bitrate = 2_000_000
profile = "640028"
```

`capture.hflip` / `capture.vflip`（默认均为 `false`）用于画面翻转——
分别是左右镜像和上下翻转；两者同时开启即旋转 180°。**仅 libcamera 后端
支持**：翻转由 ISP 完成，零 CPU 开销。`v4l2` 后端在启动校验时会直接
报错——它的视频节点（unicam）只做 DMA 搬运、没有图像处理能力，而翻转
control 只存在于 sensor 子设备节点上，绕开 libcamera 手动设置会与 ISP
的 Bayer 顺序失配。不提供 90°/270° 旋转：树莓派 ISP 硬件不支持转置。

`conf/live777.toml` 自带注释掉的 Pi / RDK 示例。复制它们到你自己的配置中即可启用摄像头源。

### 音频源（麦克风 / sine → Opus）

原生源可以携带一条**音频腿**（`audio_capture` + `audio_encoder`），替代视频腿或与其并存。
音频管线是纯 Rust 实现（不涉及 C++ `native-pipeline`）：采集 → 经 `opus-rs` 做 Opus 编码 →
RTP 打包，线上契约固定（Opus 48 kHz，RTP payload type 111，时钟 48000，
fmtp `minptime=10;useinbandfec=1`，RFC 7587）。需要 `encoder-opus` cargo 特性；
使用真实麦克风还需要 `capture-alsa`（仅 Linux）。

纯音频最简配置——`sine` 后端生成 440 Hz 测试音，无需声卡，适合做冒烟测试和 CI：

```toml
[stream.mic]
[[stream.mic.sources]]

[stream.mic.sources.audio_capture]
backend = "sine"          # 合成 440 Hz 测试音，无需声卡

[stream.mic.sources.audio_encoder]
codec = "opus"
```

视频 + 音频（摄像头加一支 ALSA 麦克风）：

```toml
[stream.cam]
[[stream.cam.sources]]

[stream.cam.sources.capture]
backend = "v4l2"
device = "/dev/video0"
width = 1280
height = 720
fps = 30
pixel_format = "nv12"

[stream.cam.sources.encoder]
backend = "rkmpp"
codec = "h264"
bitrate = 4_000_000
profile = "640028"
gop = 60

[stream.cam.sources.audio_capture]
backend = "alsa"
device = "default"
channels = 2

[stream.cam.sources.audio_encoder]
codec = "opus"
bitrate = 64_000
```

ALSA 初次打开或配置失败会使该次启动失败；可暂时出现的 `snd_pcm_open`
错误会由 SourceManager 重试，而不是发布一条无声的音频轨。配置源的启动重试
在后台独立进行，不阻塞 HTTP 服务；按需启动遵守配置的超时时间，服务关闭会
取消等待中的重试。配置源仍在重试时，订阅会在启动时限内等待桥接创建，而不是建立
没有媒体轨的会话；超过时限仍未就绪会返回错误，客户端可以在桥接创建后重试。
纯 DataChannel 配置不等待媒体桥接。正在启动的配置源也会拒绝
与其竞争的 WHIP 发布者。启动成功后，采集会从 overrun 中恢复，并在不可恢复的
错误后关闭、重新打开 PCM（每秒重试）。采集等待有超时限制，因此设备停滞时也能停止源。
Opus RTP 时间戳按每个编码包的 `frame_ms * 48` 个采样递增，不使用采集读取
完成时的墙钟差值。

#### `audio_capture` 字段

| 字段 | 默认值 | 取值 |
|---|---|---|
| `backend` | —（必填） | `"alsa"`（麦克风；需要 `capture-alsa`）、`"sine"`（合成 440 Hz 测试音） |
| `device` | `"default"` | ALSA PCM 设备；`sine` 后端忽略此项 |
| `sample_rate` | `48000` | v1 仅支持 48000（不重采样） |
| `channels` | `2` | 1 或 2 |

#### `audio_encoder` 字段

| 字段 | 默认值 | 取值 |
|---|---|---|
| `codec` | —（必填） | 仅 `"opus"` |
| `bitrate` | `64000` | 6000–510000 bps |
| `application` | `"audio"` | `"audio"`、`"voip"`、`"lowdelay"` |
| `frame_ms` | `20` | 5、10、20、40、60 |
| `vbr` | `true` | `false` = CBR（恒定码率） |
| `inband_fec` | `false` | Opus 带内 FEC |
| `dtx` | `false` | Opus 非连续传输 |
| `complexity` | `9` | 0–10 |
| `adaptive` | 开启 | 与 `encoder.adaptive` 相同的无标签形态；下限默认 `max(bitrate / 4, 16_000)` |

在视频 + 音频源上，质量档位和自适应控制器都以视频编码器为目标
（音频腿自己的 `adaptive` 键被忽略）。在纯音频源上，仅改码率的档位会就地
调整运行中的 Opus 编码器，AIMD 控制器同样作用于它。

### 自适应码率(实验性) {#adaptive-bitrate}

原生编码源**默认开启**自适应码率 —— 运行中的编码器目标码率由
WHEP 订阅端的 RTCP 反馈驱动(issue #409):每秒采样一次丢包(优先 TWCC,
否则用 Receiver Report 的 `fraction_lost`),由 AIMD 控制器在运行时调整
编码器。无需任何配置键;只有两个可选形态:关闭和自定义下限:

```toml
[stream.pi-cam.sources.encoder]
bitrate = 4_000_000           # 上限 —— 控制器只从这里往下调
# adaptive = false            # 严格固定码率(关闭 AIMD)
# adaptive = { min_bitrate = 500_000 }
                              # 自定义下限(默认:声明了档位时取最低档,
                              # 否则 max(bitrate / 8, 300_000))
```

语义:丢包连续两个窗口超过 5% 就把码率降 15%;持续 10 秒无丢包则回升目标
码率的 5%。多个订阅者时按最差链路决定 —— 共享编码器会被一起拉低,单个弱网
订阅者会拖累整条流(根本解法是 simulcast;不能接受时设 `adaptive = false`)。
加入不到 5 秒的订阅者不纳入统计(解码器启动期的丢包属正常)。运行时调码率
目前支持 `rkmpp` 和 `v4l2-m2m` 后端;其他后端会打印警告并自动停用控制器。

### 码率遥测与质量档位

`GET /api/sources/:streamId/bitrate` 报告该源编码器码率当前的驱动
方式 —— `adaptive`(上面的 AIMD 控制器)或 `fixed` —— 以及当前
码率(见 [HTTP API 文档](./live777-api.md))。控制通过**质量档位**
进行:命名的源参数预设,通过 `POST /api/sources/:streamId/tier`
应用。档位是源自身结构的部分覆盖 —— 可选的 `capture` 和
`encoder` 块里放要改的参数;未写的参数保持配置值:

```toml
[stream.pi-cam.sources.encoder]
bitrate = 4_000_000        # AIMD 的启动上限
adaptive = { min_bitrate = 300_000 }  # 可选;AIMD 默认开启

# 纯编码器档:原地调运行中的编码器,无缝切换
[[stream.pi-cam.sources.tiers]]
name = "mid"
encoder = { bitrate = 2_000_000 }

# 阶梯档:采集几何 + 编码预算,通过重建采集+编码管线切换
# (亚秒级断帧,订阅者保持连接)。这里省略 encoder.bitrate ——
# 按 640x480x15 以 ~0.07 bpp 推导(约 645 kbps)
[[stream.pi-cam.sources.tiers]]
name = "low"
capture = { width = 640, height = 480, fps = 15 }
```

档位放在 `capture`/`encoder` 同级(而不是 encoder 块内),因为一个
档位横跨两个块:`encoder` 覆盖调编码器,而 `capture` 覆盖要改采集
配置(livehal 没有 scaler 环节 —— 采集尺寸就是编码器输入尺寸,
帧率也是采集侧属性)。纯编码器档原地无缝切换;动了采集几何的档位
会在流的下方重建视频管线 —— RTP 会话保持存活,订阅者只会看到
短暂定格和一次带内 SPS/PPS 变更。配置了音频腿时,音频采集和 RTP
打包在视频重建及回滚期间继续运行,音频 SSRC 和时间戳基准保持不变。
`capture.width`/`height` 必须成对
设置,可以是传感器支持的任意尺寸 —— 包括高于启动配置(档位阶梯的
顶端不必是启动档,例如 972p30 启动配 1080p20 最高档);`capture.fps`
同样可以是传感器支持的任意帧率(低延时档可以用分辨率换帧率,例如
OV5647 上的 480p60 档 —— 不支持的模式会在应用时被拒绝并回滚)。
`encoder.bitrate` 同样可以高于启动的 `encoder.bitrate`(仅受编码器
有符号 32 位控制范围约束),因此阶梯顶端可以携带比启动档更高的码率
—— 而且它是*可选*的:省略时按档位的生效几何以 ~0.07 bpp 推导
(下限 50 kbps),手工调优的阶梯通常也落在这个附近;内容特殊(如
运动场景)或想在同分辨率出高清/经济两档时再显式指定。空档位
(什么都没设置)会被拒绝。

应用档位*不会*挂起自适应控制器:档位的码率成为 AIMD 的新上限,
它会在档内继续跟随网络状况调节。重建失败(例如摄像头拒绝新尺寸)
会回滚到之前的配置;档位的字段总是叠加在配置的采集参数上:未
设置的字段回落到配置值,因此混合阶梯(纯码率档与几何档并存)语义
是明确的。同一机制日后还可以扩展到切换源的*类型*(例如从摄像头
切到 RTSP 地址)——档位描述的是源配置,而不是编码器内部。

### 后端命名

| 层级 | 取值 |
|-------|-------|
| `capture.backend` | `"libcamera"`, `"v4l2"`, `"mock"` |
| `encoder.backend` | `"v4l2-m2m"`, `"rdk"`, `"rkmpp"`, `"cedar"`, `"axera"` |

### pixel_format 取值

| TOML 字符串 | RawPixelFormat | 数值 |
|---|---|---|
| `yuyv`, `yuyv422` | Yuyv422 | 0 |
| `nv12` | Nv12 | 1 |
| `yuv420`, `yuv420p` | Yuv420p | 2 |
| `rgb888`, `rgb` | Rgb888 | 4 |
| `uyvy`, `uyvy422` | Uyvy422 | 5 |

### codec 取值

| TOML 字符串 | VideoCodec | 数值 |
|---|---|---|
| `h264` | H264 | 100 |
| `h265`, `hevc` | H265 | 101 |
| `av1` | Av1 | 102 |
| `vp8` | Vp8 | 103 |
| `vp9` | Vp9 | 104 |

## 特性标志

特性分为采集后端、编码后端和便捷预设三类。所有后端特性都隐含 `native-source`，而 `native-source` 又会启用 `source`（自动启动）和 `dep:livehal`。

### 采集后端

| 特性 | 后端 |
|---------|------|
| `capture-libcamera` | libcamera（树莓派 CSI 摄像头） |
| `capture-v4l2` | V4L2 视频采集（USB 摄像头、通用 Linux） |
| `capture-mock` | 合成 NV12 帧（可选图案，默认 `smpte75`；带帧计数验证元素）；不打开设备 —— 无摄像头编码器 bring-up/测试 |
| `capture-isp-mpp` | 全志 ISP MPP（`libAWIspApi`/`libisp`）VIN 采集（如 V861 / sun252iw1；支持 `ve_online` VI→VE 硬件直通通道） |
| `capture-alsa` | ALSA 音频采集（麦克风，仅 Linux；隐含 `encoder-opus`） |

### 编码后端

| 特性 | 后端 |
|---------|------|
| `encoder-v4l2-m2m` | V4L2 Memory-to-Memory 硬件编码器 |
| `encoder-rdk` | 地平线 RDK X5 硬件编码器 |
| `encoder-rkmpp` | 瑞芯微 MPP 硬件编码器（仅 aarch64） |
| `encoder-cedar` | 全志 cedar VE 硬件编码器（`libcedarc` 动态库接口，如 A733/sun60iw2；`libcedarc_mpp` 异步/在线通道接口，如 V861/sun252iw1 —— 按 `vencoder.h` 自动检测） |
| `encoder-axera` | 爱芯元智 MSP VENC 硬件编码器（AX620Q / AX620E / AX630C / AX650N；支持 H.264/H.265、CBR/VBR 与运行时动态调码率） |
| `encoder-opus` | Opus 音频编码器（纯 Rust `opus-rs`；搭配 `sine` 测试音或 ALSA 麦克风） |

### 平台预设

| 预设 | 展开为 |
|--------|-----------|
| `native-rpi` | `capture-libcamera, capture-v4l2, encoder-v4l2-m2m` |
| `native-generic-v4l2` | `capture-v4l2, encoder-v4l2-m2m` |
| `native-rdk` | `capture-v4l2, encoder-rdk` |
| `native-rkmpp` | `capture-v4l2, encoder-rkmpp` |
| `native-cedar` | `capture-v4l2, encoder-cedar`（全志 A733，另为 V4L2 采集编译进 `AWIspApi` ISP 钩子） |
| `native-axera` | `capture-v4l2, encoder-axera`（爱芯元智 MSP 平台：AX620Q、AX620E、AX630C、AX650N） |

无需额外加 `--features source`——预设已经包含自动启动。

```bash
# 树莓派 CSI
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rpi,webui

# 通用 Linux V4L2
cargo build --bin live777 --release \
  --no-default-features --features native-generic-v4l2,webui

# RDK X5
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rdk,webui

# 瑞芯微 RKMPP（RK3588、RV1126B）
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rkmpp,webui
```

## 构建 {#build}

::: tip 预编译二进制
通常不需要自己编译：自 `v0.10.0` 起的 Release 会发布原生构建（树莓派用
`live777-<版本>-aarch64-unknown-linux-gnu-rpi.tar.gz`，RK3588/RV1126B 用
`-rkmpp.tar.gz`）。见[安装部署](./installation.md#arm-boards)和
[树莓派部署指南](./raspberry-pi.md)。只有需要未发布的改动、或 RDK X5
（无预编译资产，需要 `RDK_SYSROOT`）时才从源码构建。
:::

### 前置要求

- CMake ≥ 3.16
- C++17 编译器（gcc 或 clang）
- 按需准备平台 SDK（libcamera、RDK sysroot）

### 树莓派（libcamera）

```bash
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rpi,webui
```

交叉编译时，`just rpi-cross-build` 默认使用已内置 Raspberry Pi libcamera
sysroot 的 GHCR cross 镜像。只有需要覆盖为从设备同步出的 sysroot 时才设置
`RPI_SYSROOT`。

### 通用 Linux V4L2

```bash
cargo build --bin live777 --release \
  --no-default-features --features native-generic-v4l2,webui
```

### RDK X5

```bash
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rdk,webui
```

需要带有 `hb_media_codec` 库的 RDK sysroot。必须设置 `RDK_SYSROOT` 指向 sysroot 路径；没有默认值。

> **注意：** DMA-BUF 零拷贝编码路径尚未实现。详见上文“架构”章节中的 DMA-BUF 说明。

### 瑞芯微 RKMPP（RK3588、RV1126B）

```bash
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-rkmpp,webui
```

需要 Rockchip MPP 库（`librockchip_mpp`）及头文件。交叉编译时设置 `RKMPP_SYSROOT` 指向包含它们的 sysroot。rkmpp 编码器仅接受 NV12 输入，请搭配 `pixel_format = "nv12"` 采集。

> **注意：** rkmpp 的 profile 配置比其他后端更严格。H.264 时 `profile` 必须是 6 位 profile-level-id 十六进制串（如 `"420028"` = Baseline Level 4.0，`"640028"` = High Level 4.0），且不允许单独的 `level` 字段——level 已编码在十六进制串中。H.265 时使用 `profile = "main"`，可选 `level`（`"3.0"`–`"5.1"`，默认 `"4.0"`）；仅支持 Main profile / Main tier。

Cross Images 工作流会发布 `ghcr.io/binbat/crossbuilder-aarch64-rkmpp:latest`，这是一个内置 MPP sysroot（位于 `/opt/rkmpp-sysroot`，由 `docker/Dockerfile.cross-aarch64-rkmpp` 构建）的 aarch64 交叉编译镜像。通过 `CROSS_TARGET_AARCH64_UNKNOWN_LINUX_GNU_IMAGE` 指定给 cross 使用，或直接运行 `just rkmpp-pack-size`；设置 `RKMPP_SYSROOT` 可改用从设备拉取的 sysroot。

### 全志 A733（Orange Pi Zero 3W，sun60iw2）

```bash
cargo build --bin live777 --release \
  --target aarch64-unknown-linux-gnu \
  --no-default-features --features native-cedar,webui,target-rtp,target-rtsp
```

采集走标准 V4L2（IMX219 CSI，协商为 `NV12M` 2-plane），编码走全志 cedar VE（`libvencoder`）。全志 VIN 管线需要用户态 ISP（`AWIspApi`）在开流前启动，`native-cedar` 已把这段生命周期通过 `ENABLE_BACKEND_SUNXI` 编译进 V4L2 采集路径（`sunxi_isp.cpp`，运行时 `dlopen` 加载 `libAWIspApi.so`）——**不要手动执行 `media-ctl` 配置链路/格式**，链路是设备树预配置的，强行设置会导致 `isp0 width error`、无法出帧。注意 ISP 挂载是编译期决定且无条件的：`native-cedar` 构建里每个 `v4l2` 采集源都会驱动 `AWIspApi`，因此该二进制无法采集非 ISP 的 V4L2 设备（如 USB 摄像头），这类设备请用 `native-generic-v4l2` 构建。

全志 cedar/ISP SDK 是设备专属闭源二进制、没有公开 apt 源。交叉编译时把从设备抽取的 sysroot（`include/` 头文件 + `lib/` 的 `libvencoder.so`、`libVE.so`、`libAWIspApi.so` 等）bake 进 cross 镜像 `/opt/sunxi-sysroot`（`docker/Dockerfile.cross-aarch64-sunxi`），或设置 `SUNXI_SYSROOT` 指向该目录由 cross 挂载。运行 `just cedar-cross-build` 即可。目标机上还需 `sudo modprobe vin_v4l2`（Trixie 不自动加载 VIN 驱动）。也可以直接在设备上原生构建：SDK 头文件在 `/usr/include/vencoder.h`、库在多架构 lib 目录时，`cargo build --features native-cedar` 无需 `SUNXI_SYSROOT` 即可编译出真实编码器。

cedar 编码器支持 `codec = "h264"`（默认，所有浏览器可解，推荐用于 WHEP 观看）和 `codec = "h265"`（`profile = "main"`，可选 `level = "3.0"`–`"5.1"`，默认 `"4.0"`）。H.265 在同画质下约省一半码率，但浏览器解码 WebRTC HEVC 需要硬件支持（无软件回退），因此建议用于录像、RTSP/RTP target、级联链路而非浏览器播放。H.264 的 `profile` 必须是 6 位 profile-level-id 十六进制串（与 rkmpp 一致），且**只接受 High profile**（如 `"640028"` = High Level 4.0）：A733 的 cedar VE 在 Baseline/Main 下出的流与自身 SPS 不一致，解码会是绿/灰画面。十六进制串里的 level 会被如实采用。

> **注意：** 尚未做 4K 调优（本板 IMX219/ISP 管线被设备树锁定在 1920x1080@30）。cedar 的 IDR 帧本身不含参数集，编码器已在每个关键帧前注入 SPS/PPS（H.265 另有 VPS），保证 WHEP 订阅者随时可解码。DMA-BUF 零拷贝已支持：采集和编码两侧同时设 `prefer_dmabuf = true` 即可。
>
> **板卡识别陷阱：** 厂商 Trixie 镜像在 sun60iw2 各板型间共用——设备树在 Zero 3W 上也报 `xunlong,orangepi-4-pro`，不要以 DT 型号字符串判断板名（看内存/存储更可靠：入门版 Zero 3W 是 1GB 内存、纯 SD 卡）。

### 全志 V861（Avaota F2，sun252iw1）

V861 使用静态链接的 `libcedarc_mpp` 编码 API 与 `libAWIspApi`/`libisp` VIN 采集后端（`capture-isp-mpp` + `encoder-cedar`）。先用 `livehal/native-pipeline/v861/build-rv64-sysroot.sh` 生成 ELF64 `lp64d` musl64 sysroot（脚本同时将 `OnlineVenc` 线程栈打补丁扩至 2 MiB，并校验全部 `.a` 静态库），再使用 nightly `-Zbuild-std=std,panic_abort` 交叉编译：

```bash
./livehal/native-pipeline/v861/build-rv64-sysroot.sh \
  /path/to/tina-v861-rv64 /path/to/v861-cedar-sysroot-rv64

TC=/path/to/Xuantie-900-gcc-linux-6.6.36-musl64-x86_64-V3.3.0/bin
export PATH="$TC:$PATH"
export SUNXI_SYSROOT=/path/to/v861-cedar-sysroot-rv64
export CC_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-gcc"
export CXX_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-g++"
export AR_riscv64gc_unknown_linux_musl="$TC/riscv64-unknown-linux-musl-ar"
export CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_MUSL_LINKER="$TC/riscv64-unknown-linux-musl-gcc"
export RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=no"

cargo +nightly build --target riscv64gc-unknown-linux-musl \
  -Zbuild-std=std,panic_abort --release --bin live777 \
  --no-default-features --features capture-isp-mpp,encoder-cedar,rtsp,webui
```

上板如需覆盖内置 `ov13850_mipi_isp610` 调优参数，请将传感器 ISP 调优文件放到 `/tmp/isp_test/color/isp_param_config.bin`。启用零拷贝 VI→VE 在线通道时需同时设置 `capture.ve_online = true` 与 `encoder.online_channel = true`（见下方配置示例）。

### 爱芯元智 AX620Q / AX620E（爱芯派 Zero）

爱芯元智平台使用 MSP VENC 用户态库（`libax_venc.so` + `libax_sys.so`）进行 H.264 / H.265 硬件编码（`encoder.backend = "axera"`）。在 32 位 uClibc 板卡（如爱芯派 Zero / AX620Q）上，先用 `livehal/native-pipeline/axera/build-ax620q-sysroot.sh` 准备 sysroot，再使用 nightly `-Zbuild-std=std,panic_abort` 交叉编译：

```bash
./livehal/native-pipeline/axera/build-ax620q-sysroot.sh \
  /path/to/ax620q_bsp_sdk/msp/out/arm_uclibc /path/to/ax620q-sysroot \
  /path/to/board-opt-lib

TC=/path/to/arm-AX620E-linux-uclibcgnueabihf/bin
export PATH="$TC:$PATH"
export AXERA_SYSROOT=/path/to/ax620q-sysroot
export CC_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-gcc"
export CXX_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-g++"
export AR_armv7_unknown_linux_uclibceabihf="$TC/arm-AX620E-linux-uclibcgnueabihf-ar"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_UCLIBCEABIHF_LINKER="$TC/arm-AX620E-linux-uclibcgnueabihf-gcc"
export RUSTFLAGS="-C link-arg=-Wl,-rpath,/opt/lib"

cargo +nightly build --target armv7-unknown-linux-uclibceabihf \
  -Zbuild-std=std,panic_abort --release --bin live777 \
  --no-default-features --features capture-mock,encoder-axera,rtsp,webui
```

`axera` 编码器接受 NV12 输入（`pixel_format = "nv12"`），支持 `h264`（通过 6 位十六进制 `profile-level-id` 指定 Baseline/Main/High）与 `h265`（`profile = "main"`），支持 `bitrate_mode`（默认 `"cbr"` 或 `"vbr"`），并通过 `AX_VENC_SetRcParam` 支持自适应码率与质量档位热切换。

### macOS（仅开发 / 检查）

```bash
cargo check --no-default-features
cargo check --features native-rpi,webui
```

> **注意：** 在 macOS 和 Windows 上，原生后端特性会被构建脚本静默跳过；不会调用 CMake，也不会链接原生符号。你可以用原生特性运行 `cargo check` 做静态检查，但生成的二进制无法在这些平台上使用原生源。

### 环境变量

| 变量 | 用途 |
|----------|---------|
| `RPI_SYSROOT` | 可选的树莓派 sysroot，需包含 `libcamera-dev`；会覆盖 RPi cross 镜像内置的 sysroot。 |
| `RDK_SYSROOT` | 地平线 RDK X5 SDK sysroot 路径。在 aarch64 上构建 `encoder-rdk` / `native-rdk` 时**必须**设置。 |
| `RKMPP_SYSROOT` | 包含 Rockchip MPP 库和头文件的 sysroot 路径。在 aarch64 上构建 `encoder-rkmpp` / `native-rkmpp` 时使用。 |
| `SUNXI_SYSROOT` | 全志 cedar/ISP SDK sysroot（`include/` + `lib/`）。为 A733（`aarch64`）或 V861（`riscv64`，使用 `native-pipeline/v861/build-rv64-sysroot.sh` 构建）提供头文件和库。 |
| `AXERA_SYSROOT` | 爱芯元智 MSP SDK sysroot（`include/` + `lib/`），包含 `ax_venc_api.h`、`ax_sys_api.h` 与 `libax_{venc,sys,ivps,proton,engine,interpreter}.so`（可用 `native-pipeline/axera/build-ax620q-sysroot.sh` 准备）。 |
| `LIVEHAL_CXX_STDLIB` | 覆盖要链接的 C++ 标准库（如 `stdc++`、`c++` 等），用于交叉编译工具链。 |
| `LIVEHAL_RDK_ALLOW_UNDEFINED` | 设为 `1` 可在 sysroot 不完整时允许 RDK 共享库存在未解析符号。 |

## 后端选择（构建时）

CMake 后端根据启用的采集/编码特性推断：

| 启用的特性 | 选定后端 | CMake 开启的宏 |
|-------------------|------------------|-------------------|
| `capture-libcamera` | `rpi` | `ENABLE_BACKEND_PI`, `ENABLE_CAPTURE_LIBCAMERA`, `ENABLE_CAPTURE_V4L2`, `ENABLE_ENCODER_V4L2_M2M` |
| aarch64 上的 `encoder-rdk` | `rdk-x5` | `ENABLE_BACKEND_RDK_X5`, `ENABLE_CAPTURE_V4L2`, `ENABLE_ENCODER_RDK_X5` |
| aarch64 上的 `encoder-rkmpp` | `rkmpp` | `ENABLE_CAPTURE_V4L2`, `ENABLE_ENCODER_RKMPP` |
| `encoder-cedar` + `capture-v4l2`（`libcedarc`） | `sunxi` | `ENABLE_BACKEND_SUNXI`, `ENABLE_CAPTURE_V4L2`, `ENABLE_ENCODER_CEDAR` |
| `capture-isp-mpp` / `encoder-cedar`（`libcedarc_mpp`） | `sunxi` | `ENABLE_CAPTURE_ISP_MPP`, `ENABLE_ENCODER_CEDAR` |
| `encoder-axera` | `axera` | `ENABLE_ENCODER_AXERA`（+ `ENABLE_CAPTURE_V4L2` / `ENABLE_CAPTURE_MOCK`） |
| `capture-v4l2` / `encoder-v4l2-m2m` | `generic-v4l2` | `ENABLE_CAPTURE_V4L2`, `ENABLE_ENCODER_V4L2_M2M` |
| `capture-mock`（未选定平台编码器时） | `generic-v4l2` | `ENABLE_CAPTURE_MOCK` |

`capture-mock` 与平台无关：它会以 `ENABLE_CAPTURE_MOCK` 传入上述每个分支，因此 mock 采集可与任意被选中的编码后端搭配。

当没有启用任何 `capture-*` 特性时，CMake 会被完全跳过。仅启用编码特性**不会**触发 CMake 构建——SourcePipeline 需要一个采集后端。

`capture-libcamera` 与 `encoder-rdk`、`encoder-rkmpp`、`encoder-cedar`、`encoder-axera`、`capture-isp-mpp` 互斥。如果同时启用，构建脚本会发出警告并忽略不兼容的特性，选择 `rpi`（libcamera）后端。

## 配置示例

### 树莓派 CSI

```toml
[stream.pi-cam]
[[stream.pi-cam.sources]]

[stream.pi-cam.sources.capture]
backend = "libcamera"
device = "0"
width = 640
height = 480
fps = 30
pixel_format = "yuv420"

[stream.pi-cam.sources.encoder]
backend = "v4l2-m2m"
codec = "h264"
bitrate = 1_000_000
profile = "baseline"
level = "3.1"
gop = 60

[stream.pi-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

### 树莓派 USB V4L2

使用打包 UYVY 格式的采集设备时，可以设置 `pixel_format = "uyvy"`
（`uyvy422` 是其别名）。generic V4L2 路径会保留采集 stride，并将 UYVY
原样传递给 V4L2 M2M，因此编码器设备也必须声明支持 UYVY 输入。

```toml
[stream.usb-cam]
[[stream.usb-cam.sources]]

[stream.usb-cam.sources.capture]
backend = "v4l2"
device = "/dev/video2"
width = 640
height = 480
fps = 30
pixel_format = "yuyv"

[stream.usb-cam.sources.encoder]
backend = "v4l2-m2m"
codec = "h264"
bitrate = 1_000_000
profile = "42001f"
gop = 60

[stream.usb-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

### RDK X5

```toml
[stream.rdk-cam]
[[stream.rdk-cam.sources]]

[stream.rdk-cam.sources.capture]
backend = "v4l2"
device = "/dev/video0"
width = 640
height = 480
fps = 30
pixel_format = "yuyv"

[stream.rdk-cam.sources.encoder]
backend = "rdk"
codec = "h264"
bitrate = 1_000_000
profile = "42001f"
gop = 60

[stream.rdk-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

### 瑞芯微 RKMPP（RK3588 / RV1126B）

```toml
[stream.rk-cam]
[[stream.rk-cam.sources]]

[stream.rk-cam.sources.capture]
backend = "v4l2"
device = "/dev/video0"
width = 1280
height = 720
fps = 60
pixel_format = "nv12"
prefer_dmabuf = true      # DMA-BUF 零拷贝（采集侧）

[stream.rk-cam.sources.encoder]
backend = "rkmpp"
codec = "h264"
bitrate = 4_000_000
profile = "420028"
gop = 120
prefer_dmabuf = true      # DMA-BUF 零拷贝（编码侧）

[stream.rk-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

### 全志 V861（VI→VE 在线通道）

```toml
[stream.f2-cam]
[[stream.f2-cam.sources]]

[stream.f2-cam.sources.capture]
backend = "isp-mpp"
device = "/dev/video0"
width = 1280
height = 720
fps = 60
pixel_format = "nv12"
ve_online = true          # VI 输出直通 VE 在线通道

[stream.f2-cam.sources.encoder]
backend = "cedar"
codec = "h265"
bitrate = 2_000_000
profile = "main"
online_channel = true     # sensor_id/bk_id 从 /dev/video0 推导

[stream.f2-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

### 全志 A733（Orange Pi Zero 3W / IMX219 CSI + cedar VE）

```toml
[stream.sunxi-cam]
[[stream.sunxi-cam.sources]]

[stream.sunxi-cam.sources.capture]
backend = "v4l2"
device = "/dev/video0"
width = 640
height = 480
fps = 30
pixel_format = "nv12"     # 协商为 NV12M（2-plane MPLANE）
prefer_dmabuf = true      # 零拷贝：VIN 缓冲区导出为 dma-buf

[stream.sunxi-cam.sources.encoder]
backend = "cedar"
codec = "h264"
bitrate = 2_000_000
profile = "640028"        # cedar H.264 只接受 High profile（见上文）
prefer_dmabuf = true      # 零拷贝：dma-buf 映射进 VE IOVA 直喂编码器
gop = 60

[stream.sunxi-cam.sources.output]
payload_type = 96
clock_rate = 90000
```

运行前先 `sudo modprobe vin_v4l2`。全志 ISP 由采集路径自动初始化，勿手动配置 media-ctl 链路。两侧都设 `prefer_dmabuf = true` 后 cedar 走零拷贝（逐平面 dma-buf → VE IOVA 映射，按采集缓冲区缓存）；导出或映射失败时自动回退 CPU 拷贝路径。

零拷贝路径需要**两侧都**设 `prefer_dmabuf`——语义和各平台支持见 [零拷贝（DMA-BUF）](#zero-copy-dma-buf)。输入必须是 NV12。

## 零拷贝（DMA-BUF）{#zero-copy-dma-buf}

启用零拷贝后，采集后端把每帧的 dma-buf 直接交给编码器——帧数据完全不经过 CPU。未启用时，每帧在输入路上被拷贝两次：先在采集侧拷进 CPU staging 缓冲，再拷进编码器输入缓冲。

缓冲区所有权是显式的：采集缓冲区在编码器硬件读完之前不会 requeue（延迟 requeue 释放契约），摄像头不可能在编码中途覆盖帧数据。缓冲区无法导出/导入、或布局与编码器不匹配（如 stride 填充）时，pipeline 逐帧回退为单次拷贝（即零拷贝前的开销），并只打印一次日志。

### 启用方式：两侧都设 `prefer_dmabuf` {#zero-copy-flags}

零拷贝是两个独立端之间的所有权契约，因此两侧都要显式开启：

| 开关 | 允许该侧…… |
|---|---|
| `capture.prefer_dmabuf` | 把缓冲区留在采集队列之外，所有权交给消费方（延迟 requeue） |
| `encoder.prefer_dmabuf` | 导入外部 dma-buf，并持有到硬件读取完毕 |

任一侧未设置时 pipeline 照常运行，只是走 CPU 拷贝路径（绝不报错）。**所有**支持的平台都用这两个开关配置零拷贝，因此 Rockchip RK3588 / RV1126B 的配置（上文 RKMPP 示例）与树莓派的形状完全一致：

```toml
[stream.cam.sources.capture]
backend = "libcamera"
device = "0"
width = 1280
height = 720
fps = 30
pixel_format = "yuv420"
prefer_dmabuf = true      # DMA-BUF 零拷贝（采集侧）

[stream.cam.sources.encoder]
backend = "v4l2-m2m"
codec = "h264"
bitrate = 2_000_000
prefer_dmabuf = true      # DMA-BUF 零拷贝（编码侧）
```

从启动日志确认是否生效——出现 `[V4l2M2mEncoder] zero-copy input enabled` 即生效；之后若出现 `frame layout not dmabuf-importable` 则说明在用拷贝回退（日志会说明是哪个布局参数不匹配）。

### 平台支持

| 平台 | 采集后端 | 编码后端 | 状态 |
|---|---|---|---|
| 树莓派 | `libcamera` | `v4l2-m2m` | 支持 |
| 树莓派 / 通用 Linux | `v4l2`（单 plane NV12 或 YUV420） | `v4l2-m2m` | 支持 |
| Rockchip RK3588 / RV1126B | `v4l2`（NV12） | `rkmpp` | 支持 |
| RDK X5 | — | `rdk` | 未实现（始终拷贝） |

### libcamera 与 v4l2 采集零拷贝的区别

| | `libcamera` | `v4l2` |
|---|---|---|
| 缓冲区来源 | libcamera 分配的 dma-buf（本来就是单 fd） | 驱动 MMAP 缓冲区经 `VIDIOC_EXPBUF` 导出（需要驱动支持） |
| 可 arm 的布局 | YUV420P——3 个 plane 以 offset 共存于一个 fd | 单 plane 连续 NV12 或 YUV420；多 fd 的 NV12M / YUV420M 保持 CPU 路径 |
| 缓冲区数量 | 12（编码器最多持有 8 个 + ISP 余量） | 16 |
| 像素转换 | 无——ISP 输出原样使用，stride 填充如实暴露 | 可 arm 格式均无转换 |

两种情况下编码器都只在采集 stride 和 plane offset 与自身单 plane 布局完全一致时才导入 dma-buf，否则走 dma_heap 池的单次拷贝回退。树莓派上 ISP 和 bcm2835-codec 都把 stride 按 64 字节对齐，常用宽度（320 / 640 / 1280 / 1296 / 1920）都能干净导入。

### 实测数据（Raspberry Pi Zero 2 W）

用本版本实测：Debian 13,OV5647,libcamera → v4l2-m2m H.264 baseline 4.0，无订阅者；稳态下单核 CPU 占比：

| 流 | 拷贝路径 | 零拷贝 | 降幅 |
|---|---|---|---|
| 1296x972@30 | ~55% | ~12% | ~4.5x |
| 1920x1080@30 | ~65% | ~12% | ~5x |
| 640x480@60 | ~40% | ~15% | ~2.7x |
| 1280x720@10 | ~17% | ~4.5% | ~3.7x |
| 320x240@10 | ~5.5% | ~3% | ~1.8x |

零拷贝路径上剩下的开销是每帧固定成本（驱动 ioctl、RTP 打包），与像素数无关——所以高帧率、小分辨率的流相对收益最小，而 1080p@30（拷贝路径下很难再同时跑别的任务）变得非常便宜。

## 树莓派说明 {#raspberry-pi-notes}

已在 Raspberry Pi Zero 2 W（Debian 13）+ OV5647（v1 摄像头）上实测验证。

### Sensor 帧率上限

采集配置里的 `fps` 是请求值：libcamera 会将其钳制到所选 sensor 模式允许的范围。实测各模式上限（OV5647；模式被选中时 `rpicam-hello` 启动日志也会打印该上限）：

| 模式 | 最高 fps |
|------|---------|
| 640x480 | ~62.5 |
| 1296x972 | ~46 |
| 1920x1080 | ~33 |
| 2592x1944 | ~15.6 |

- **60fps 只有 640x480 能达到**；请求更高只会按上限运行。120fps 不可能。
- Zero 2 W 上的大致 CPU 开销（libcamera → v4l2-m2m H.264）：640x480@30 约单核 20%，640x480@60 约 40%，1296x972@30 约 65%。
- 零拷贝可以消掉其中大部分开销——启用方法、libcamera 与 v4l2 的对比、以及这块板子的各分辨率实测数据见 [零拷贝（DMA-BUF）](#zero-copy-dma-buf)。

## 低延时推流

glass-to-glass 延时的主导因素是帧节拍而不是编码器速度：每一级（sensor 读出、采集队列、编码器输入、网络、播放器 jitter buffer）最多可以攒住一帧。帧率翻倍，每级的最坏等待减半——30→60fps（33.3 → 16.7ms）端到端通常能省 30–50ms。

代价是曝光：单帧曝光预算是 `1/fps`（60fps 最多 16.7ms，120fps 最多 8.3ms）。暗光下画面会更暗、噪点更多。树莓派上 pipeline 按 `fps` 设置 `FrameDurationLimits`，帧率保持锁定——AE 只能缩短曝光、提高增益（画面变暗/变噪，但延时保住）。

### 局域网延时预算（树莓派）

目前还没公布树莓派的 glass-to-glass 实测值——可用二维码计时法自行测量（摄像头拍摄高刷屏上的毫秒计时器，拍照对比 WHEP 播放画面与计时器读数）。640x480@60 局域网下的预算构成：

- **sensor 节拍 + ISP + 采集**：1~2 个帧周期（60fps 时 17~33ms)。
- **v4l2-m2m 编码器**：每帧几 ms;VGA 60fps 在 Zero 2 W 上余量充足（约单核 40%)。
- **局域网网络**：同网段 host 候选 ICE，几 ms。
- **浏览器播放器**：通常占比最大——Chromium 的 jitter buffer、解码和渲染一般占去一半以上。

所以在帧率之后，剩下的主要优化空间在**播放器侧**（解码/渲染路径和 jitter buffer)，而不是服务端。

### 60fps 参考配置（树莓派）

```toml
[stream.cam]
[[stream.cam.sources]]

[stream.cam.sources.capture]
backend = "libcamera"
device = "0"
width = 640
height = 480
fps = 60            # OV5647 VGA 模式上限约 62.5
pixel_format = "yuv420"

[stream.cam.sources.encoder]
backend = "v4l2-m2m"
codec = "h264"
bitrate = 2_000_000
profile = "baseline"
level = "3.1"
gop = 120           # 60fps 下 2 秒;GOP 越短,加入/恢复越快

[stream.cam.sources.output]
payload_type = 96
clock_rate = 90000
```

- 用编码器统计行（`[V4l2M2mEncoder] stats: injected=…`）确认真实帧率：它按实际采集 fps 增长。
- 播放器尽量与服务端同网段（host 候选 ICE，`ice_addrs = ["udp://auto"]`），避免中继绕行。
- 浏览器 WHEP 客户端应在 POST 前完成 ICE 候选收集（完整 SDP offer）；纯 trickle 的客户端目前连不上——见 issue [#417](https://github.com/binbat/live777/issues/417)。
