# oriel-airplay

把 oriel 桌面的一块屏幕投到大屏上。它是一个用户服务，oriel-desk 里还没有它的界面，现在只能通过 `$XDG_RUNTIME_DIR/oriel/airplay.sock` 使用，协议见 [IPC.md](IPC.md)。

画面从合成器的 `ext-image-copy-capture-v1` 取得，编成 H.264，再以 AirPlay 1 镜像协议发给接收端。它通过 oriel 自己的 `wire` 和 `protocols` 说 Wayland（`../oriel/crates/` 的路径依赖），所以要在 oriel 仓库旁边编译。

编码优先走显卡：合成器直接画进一块 dmabuf，VAAPI 接过去缩放并编码，画面不经过 CPU。合成器不给 dmabuf、没有 VAAPI 或导入失败时，自动改用共享内存加 libx264。`settings.json` 里 `"hardware": false` 可以强制走 CPU。NVIDIA 显卡通常没有 VAAPI，走 CPU。

`oriel-airplay dump` 会打印每一段的耗时。

声音默认取系统正在播放的内容（默认输出的 monitor），由 FFmpeg 的 `pulse` 输入读取，所以要有 PulseAudio 或 pipewire-pulse。以未压缩的 ALAC 帧发送，约 1.4 Mbit/s。读不到声音或接收端不接受时只投画面。`settings.json` 的 `audio`、`audio-input`、`audio-source` 可以关掉声音或换来源，换成别的来源时要能读出 44.1 kHz、16 位、双声道。

## 能投到哪里

UxPlay 和 RPiPlay 在无头环境里逐项验证过，电视上也实际测试过。

Apple TV 和校验 FairPlay 的接收端可能不行：第二条 `fp-setup` 消息是随机填的，UxPlay 和 RPiPlay 都不检查它，但真机可能检查。真正算出这条消息需要发送端 SAP，这里没有实现。

RPiPlay 用 mDNS 公布的 AirPlay 端口上没有监听，找到它之后连不上，要用 `oriel-airplay mirror --address` 指定实际端口。

支持接收端的密码（HTTP Digest，比如 `uxplay -pw`），包括接收端显示在屏幕上的随机密码。不支持配对 PIN（`uxplay -pin`，要走 SRP）。

## 调试命令

```sh
oriel-airplay outputs
oriel-airplay dump --output DP-1 --seconds 5 out.h264
oriel-airplay mirror --output DP-1 --address 192.168.0.10:7000 --password 密码
```

## 网络

投屏时本机开几个随机的 UDP 端口：回答接收端的 NTP 请求，以及声音的控制通道。防火墙挡住它们时，音画同步和丢包重传可能出问题。视频连接由本机发起。寻找设备用 mDNS（UDP 5353）。

## 许可证

GPL-3.0-or-later，见 [LICENSE](LICENSE)。`vendor/playfair/` 是 [PlayFair](https://github.com/EstebanKubata/playfair) 的 C 源码，取自 UxPlay，同为 GPL-3.0，原样保留。协议细节参考了 UxPlay 和 RPiPlay。

oriel 桌面的其他项目是 MIT。这个项目是独立进程，只通过 socket 和它们通信。
