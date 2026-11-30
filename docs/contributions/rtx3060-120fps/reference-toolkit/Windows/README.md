# Airhand 0.4.1 NVIDIA 120 fps 主机补丁

基线提交 `27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd`，版本 `0.4.1+nvidia.2-120fps`。包含前一版 NVIDIA 优先选择和混合显卡初始化修复，以及本次 GPU 处理和性能诊断改动。

当请求高于 60 fps、启用硬件和 GPU 输入、`encoder_vendor=nvidia` 时：先尝试 NVIDIA 同显卡零拷贝；跨显卡时优先用采集显卡的像素着色器缩放、旋转、转成 BT.709 有限范围 NV12，再读回紧密排列的数据交给 NVIDIA 编码器。转换使用采集显卡的 3D 引擎，实际视频编码仍使用 RTX 3060 的 NVENC。着色器失败会回退视频处理器。NV12 数据比整幅 BGRA 小，且已完成缩放。这个路径不可用时，才建立可复用的 NVIDIA BGRA 输入纹理，上传后在 NVIDIA 上缩放、转 NV12。两条路径都减少 CPU 缩放及颜色转换，跨显卡仍有回读和上传成本，不能称为零拷贝。初始化失败会回退之前的编码路径；会话本身的 GPU 错误回退逻辑保留。

60 fps 及以下保留原选择路径。GPU 上传、NV12 回读、着色器回读、零拷贝状态分别记录。NV12 输入与码流输出明确标记 BT.709 有限范围，避免解码器猜错色彩矩阵。着色器通过独立延迟上下文提交命令并恢复即时上下文状态，避免污染采集线程的渲染状态。没有改 GPU 时钟、电压、系统全局显卡偏好或解码协议。

高于 60 fps 时请求视频处理器的速度优先模式和 NVIDIA 的速度优先编码提示；驱动最终决定是否接受。DXGI 在高帧率下用非阻塞采集，空闲时在驱动调用外短暂休眠，避免等待桌面更新时长期占用编码线程也需要的 D3D 设备锁。60 fps 及以下保持原采集等待方式。

在全新官方 v0.4.1 源码目录上运行随附 `Build-Nvidia.ps1 -SourceDirectory D:\AirhandSource`；使用 Visual Studio x64 Developer PowerShell，先准备 Git、Node、Bun、Rust MSVC、Windows SDK 和上游构建依赖。脚本应用补丁、检查前端并构建 NSIS 安装包，不会替换正在运行的服务。默认 relay 为原公开默认地址，可用脚本参数指定自己的中转。

`Apply-Patch.ps1` 只接受上述精确提交，先检查再应用，完整应用后可重复验证。已有旧 NVIDIA 补丁或其他改动请保留原目录，使用全新检出。未来上游需要人工移植并重新测试。

真实硬件回归（源码 `client/src-tauri` 中，构建时设置 `$env:AIRHAND_ENCODER_VENDOR='nvidia'`，FFmpeg 在 PATH）：

```powershell
cargo test --lib nvidia_upload_scales_and_decodes_at_120 -- --ignored --nocapture --test-threads=1
cargo test --lib compact_nv12_readback_encodes_at_120 -- --ignored --nocapture --test-threads=1
cargo test --lib nv12_shader_rotates_crops_and_scales -- --ignored --nocapture --test-threads=1
cargo test --lib nvidia_preference_survives_foreign_capture_adapter -- --ignored --nocapture --test-threads=1
```

新增回归验证奇数源宽高、GPU 缩放、颜色顺序、交替帧、运行中码率更新以及 H.264/HEVC 严格解码。实际性能使用 release 程序 `airhand.exe --benchmark-nvidia-120 D:\AirhandBenchmark` 测量。输出仅包含合成视频和性能数字，不保存桌面截图或桌面视频；PASS 只表示编码成功，不能当作达到 120 fps。

上游及本补丁按 MIT 许可提供；不包含私人配置、配对密钥或签名私钥。
