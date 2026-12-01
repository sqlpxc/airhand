# NVIDIA 混合显卡编码与 Android 120 fps：v0.4.1 参考贡献

本贡献处理两个实际问题：屏幕接在 Intel 显卡上时，Windows 被控端没有使用用户希望的外接 RTX 3060 编码；Android 画质菜单最高只提供 60 fps。基线是 `27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd`（v0.4.1）。代码按上游 MIT 许可提供。

用户设备为 Huawei MatePad 11.5S（用户确认运行 Android）和外接 RTX 3060 12GB 的 Windows 电脑。用户在 2026-11-30 补充反馈：**平板已经实际测试，能达到 100 帧以上**。这是用户的实机反馈，尚未附对应的分辨率、编码格式、码率、网络条件、测试持续时间、截图或逐帧记录，不能据此声称所有档位稳定 120 fps。详见 [实机反馈](USER-TEST.md)。

## 建议的审阅顺序

1. `client/src-tauri/src/config.rs`、`host/encoder/mf.rs`、`host/capture/dxgi/hybrid.rs`：显式 NVIDIA 偏好、MFT 选择、混合显卡初始化。
2. `host/encoder/nv12_shader.rs`、`nv12.hlsl`、`host/encoder/mod.rs`：采集 GPU 先缩放/旋转/转换为紧密 NV12，再交给 NVIDIA 编码；查看错误回退与资源生命周期。
3. `host/capture/dxgi.rs` 和 `host/pipeline.rs`：高帧率非阻塞采集与 GPU 处理错误回退。
4. Android `Model.kt`、`VideoDecoder.kt`、`RefreshPolicy.kt`、`SessionActivity.kt` 与会话 UI：120 fps 档位、解码提示、显示模式请求和状态信息。
5. 本目录测试报告、公开复现工具与下面的限制。

## Windows 的具体变化

- `encoder_vendor` 接受 `auto` / `nvidia`，默认仍为 `auto`。配置文件可显式设置 `encoder_vendor = "nvidia"`；也可以在构建时设置 `AIRHAND_ENCODER_VENDOR=nvidia` 作为默认值。没有硬编码 RTX 3060 型号；按 NVIDIA 编码器能力筛选，其他型号仍需测试。
- 保留物理显示器所属显卡进行采集。初始化首选 NVIDIA MFT 时，通过线程局部状态临时请求高性能偏好；退出、嵌套调用和异常后恢复。沿用上游既有的进程内混合显卡兼容机制，没有更改系统注册表或全局显卡偏好。该机制依赖上游已使用的非公开 Windows 接口，需要维护者特别审阅。
- 高于 60 fps、硬件与 GPU 输入启用且 NVIDIA 被选为首选时，先尝试同显卡零拷贝。跨显卡时使用采集 GPU 像素着色器完成缩放、旋转、BGRA → BT.709 有限范围 NV12，回读较小的紧密排列数据，再由 NVIDIA MFT / NVENC 编码。
- 着色器失败回退到视频处理器 NV12 路径；仍不可用时保留可复用 NVIDIA BGRA 上传路径及原有路径。跨显卡路径存在回读与上传，不能称为零拷贝。
- 高帧率采集使用非阻塞 DXGI，空闲等待放在驱动调用外，减少持有共享 D3D 锁的时间。60 fps 及以下保留原采集等待方式；GPU 输入状态和错误回退随新的处理路径更新。
- 输入与输出标记 BT.709 有限范围；着色器使用独立延迟上下文提交，并恢复即时上下文状态。请求速度优先提示，由驱动决定是否接受。
- 加入 `--benchmark-nvidia-120 OUTPUT_DIRECTORY` 诊断入口。仅保存合成视频和统计数据，不保存实际桌面截图或录像；诊断不安装或替换服务。

本贡献使用 NVENC 专用视频编码单元。提高 CUDA / 3D 占用率并非目标；GPU 缩放与转换用于减少进入编码器之前的处理成本。

## Android 的具体变化

| 档位 | 目标 | 码率上限 | 分辨率限制 |
| --- | --- | --- | --- |
| 120 帧·流畅 | 120 fps | 28 Mbps | 短边 1080 |
| 120 帧·高清 | 120 fps | 48 Mbps | 短边 1440 |
| 120 帧·原始分辨率 | 120 fps | 80 Mbps | 现有原始分辨率与解码能力限制 |

保留原有档位、画面比例、协议和拥塞自适应；档位选择可以持久化。向 MediaCodec 提供帧率及 operating-rate 提示，厂商拒绝时回退低延迟配置和原配置。只在当前物理分辨率的显示模式中选择，120 fps 优先整倍数刷新率（例如 120 Hz），不主动改变平板 UI 分辨率。会话停止时恢复窗口刷新率偏好并清除 Surface 帧率提示。状态浮窗区分目标 fps、接收视频 fps 和系统报告的显示 Hz。

实际支持与效果由 Android 系统、解码器和显示硬件决定。当前 PR 保留上游包名、版本号与更新机制。此前外接鼠标滚轮实现继续在 PR #75 单独审阅，没有加入本 PR 的活动源码；`reference-toolkit` 则保留已交付的滚轮 + 120 fps 完整累积补丁供复现。

## 本机主机测量与编码选择

最终交付的 release 程序在 Intel 显示输出 + RTX 3060 编码环境运行。主屏为 2880×1920、144 Hz；在复用缓冲区的桌面快照重复处理组中得到：

| 输出尺寸 | H.264 平均 / P95 | H.265 平均 / P95 |
| --- | --- | --- |
| 1620×1080 | 8.14 / 9.70 ms | 8.19 / 10.39 ms |
| 2160×1440 | 12.32 / 17.16 ms | 12.37 / 17.78 ms |
| 2880×1920 | 20.12 / 24.17 ms | 20.22 / 24.73 ms |

120 fps 每帧预算约 8.33 ms；1080 短边档最接近预算，P95 仍超过预算。这是重复桌面快照的主机处理测试，每个组合 6 帧预热、60 帧计时，不含动态桌面持续采集、网络、平板解码和最终显示。**不能把 `1000 / 平均耗时` 当成平板端实际帧率**。测试不是长期稳定性证明，详见 [performance.json](reports/performance.json)。

两种编码在此次测试中没有显著速度优势。推荐首先以 H.264 + 1080 短边档验证高帧率，再在相同档位比较 H.265 的画面与平板解码。当前 NVIDIA H.264 的长期参考帧恢复路径有测试依据；HEVC 未启用该功能。没有受控画质比较，不能仅据此宣布某种编码普遍更优。

## 验证与复现

- 完整已交付累积版本：Android 185 个单元测试、24 套件通过；lint 0 错误、24 个既有警告。模拟器验证覆盖安装、启动与设置持久化。Windows 编码器 8 项通过（另 7 项 ignored）、采集 14 项、管线 2 项、配置 14 项通过；前端 128 项和类型检查通过。
- 硬件专项覆盖 NVIDIA 上传缩放、混合显卡选择、紧密 NV12 编码、四种旋转、奇数尺寸、BT.709 颜色、交替帧无残留、运行中改码率与错误边界。
- 最终 release 诊断的 20 个用例成功；8 段合成码流各 132 帧严格解码通过，并检查尺寸与 BT.709 有限范围信息。**PASS 表示用例成功，不表示达到 120 fps。**
- [contribution-source-map.json](reports/contribution-source-map.json) 说明本 PR 活动源码与已验证版本的对应关系：23 个活动文件，21 个规范化换行后完全一致；两处 UI 文件仅移除独立滚轮入口与导入。官方应用身份和版本文件保留上游原样。贡献分支 Android 的独立复验结果见 [VALIDATION.md](VALIDATION.md)。
- 详细报告与原发布分支验证范围在本目录。没有把旧测试结果写成本 PR 所有平台的新构建结果。

Windows 请按上游要求进入 x64 Visual Studio Developer PowerShell，设置 `AIRHAND_ENCODER_VENDOR=nvidia`，按上游方式构建。硬件测试在 `client/src-tauri` 中执行，需对应显卡、驱动以及 PATH 中的 FFmpeg：

```powershell
cargo test --lib nvidia_upload_scales_and_decodes_at_120 -- --ignored --nocapture --test-threads=1
cargo test --lib compact_nv12_readback_encodes_at_120 -- --ignored --nocapture --test-threads=1
cargo test --lib nv12_shader_rotates_crops_and_scales -- --ignored --nocapture --test-threads=1
cargo test --lib nvidia_preference_survives_foreign_capture_adapter -- --ignored --nocapture --test-threads=1
```

使用本 PR 构建的 release EXE，而不是上游未修改的 EXE，运行：

```powershell
.\airhand.exe --benchmark-nvidia-120 D:\AirhandBenchmark
node .\docs\contributions\rtx3060-120fps\reference-toolkit\Verify-Synthetic.mjs D:\AirhandBenchmark
```

第二步需要 FFmpeg / FFprobe。执行诊断不要求替换现用服务；无参数启动 EXE 则是普通 Airhand。

Android 使用上游 JDK / SDK / NDK 和 Rust 依赖：

```powershell
cd android
.\gradlew.bat :app:testReleaseUnitTest :app:lintRelease
```

`reference-toolkit` 中的应用/构建脚本只用于**全新官方 v0.4.1**，会应用包含滚轮与独立包名的完整交付补丁。不要在本贡献分支上再次应用。里面的安装说明和验证范围是原始交付快照；当前用户实机更新以 `USER-TEST.md` 为准。私钥、个人配置、配对凭据、二进制安装包及安装备份没有上传。

## 合并前仍需维护者判断

这是供审阅的参考实现，提交为草稿 PR。尚需其他 NVIDIA / 非 NVIDIA 显卡、Windows 驱动版本与 Android 设备的回归，评估高帧率码率上限、配置入口和诊断入口的长期维护方式。当前主机只有一种混合显卡拓扑的测试证据，非 Windows 平台未重新构建。未来版本需要移植与测试，不能保证自动兼容。
