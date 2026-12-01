# Airhand v0.4.1：外接鼠标滚轮与 120 fps 安卓补丁

基于上游提交 `27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd`。应用包名 `app.airhand.android.wheelpatch`，显示名称 Airhand Wheel，版本 `0.4.1-wheelpatch.2-120fps`。这不是上游官方发布。

## 实现范围

- 包含此前外接鼠标滚轮补丁及其设置、测试。
- 添加 120 fps 三个预设：短边 1080 / 28 Mbps、短边 1440 / 48 Mbps、原始分辨率 / 80 Mbps。码率为自适应上限。
- 请求当前物理分辨率下合适的显示模式；120 fps 优先 120 Hz 而非 144 Hz。退出会话恢复原窗口偏好。
- 向 MediaCodec 提供帧率和 operating-rate 提示；不接受提示的设备回退原低延迟配置。
- 持久化画质和编码选择；状态浮窗增加目标 fps 和系统报告的平板刷新率。
- 安卓不改变 Rust、协议、确认窗口和解码队列上限。电脑端另有 `Windows` 子目录中的 NVIDIA 高帧率处理补丁，需要更新电脑程序才能使用新增优化。

刷新率和解码提示均由系统及硬件最终决定。收到 120 fps 不等于实际显示每一帧。实机解码、显示、网络仍需要测量。

## 在干净的 v0.4.1 上应用

需要 Git、Node.js、JDK 17、Android SDK 35，以及上游要求的 NDK。建议源码放纯英文路径。

```powershell
git clone https://github.com/sqlpxc/airhand.git D:\Airhand120Source
git -C D:\Airhand120Source checkout --detach 27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd
node .\apply.mjs D:\Airhand120Source --check
node .\apply.mjs D:\Airhand120Source
```

`android-payload.json` 包含 23 个公开源码文件及修改前后校验值。脚本先检查全部目标，再写入。已有旧滚轮补丁或用户修改时会拒绝覆盖，应保留原目录并使用全新检出。重复运行完整补丁可验证已应用状态。

## 构建

使用自己的签名密钥。覆盖安装必须使用原安装包相同的签名；本交付不包含用户私钥。

准备已验证的官方 v0.4.1 APK（SHA256 为 `ece78a803787a64c6b1231b0657a29f9590bec2364d47b58ed0e491d2f1d1010`），脚本从中提取同版本 JNI 库，避免重新构建未修改的 Rust。原生源码有修改时不能使用这个捷径。

```powershell
$env:ANDROID_HOME='D:\AndroidSdk'
$env:AIRHAND_SERVER='你的中转地址:4433'
$env:AIRHAND_SERVER_FP='你的中转证书指纹'
$env:AIRHAND_UPDATE_REPO=''
$env:AIRHAND_KEYSTORE_PASSWORD='你的密钥密码'
.\Build-Android.ps1 -Source D:\Airhand120Source -ReferenceApk D:\Airhand_0.4.1_android.apk -Keystore D:\keys\your-key.jks -KeyAlias your-key
```

脚本运行 release 单元测试、lint 和 release 打包，并打印实际 APK 路径。当前机器仅因已装 NDK 27.1，使用可选 `local-build.init.gradle` 替换 NDK 版本；正常安装上游 NDK 27.2 时无需该文件。

## 跟随上游更新

保留本源码包、修改记录和原签名密钥。当前脚本只接受上述 v0.4.1 提交，未来版本会明确停止，不能保证任意更新自动兼容。移植时比较滚轮事件入口、画质设置、会话与解码/刷新率接口，将补丁合入新版本，再重新运行测试、检查签名并在 MatePad 上验证。不要使用旧 `wheel-patch/apply.mjs` 覆盖本合并补丁。

## 电脑测试工具

交付中的可选 `Airhand-120FPS-Diagnostic.exe` 增加 `--benchmark-nvidia-120 OUTPUT_DIR`，不会安装或替换现有服务。以合成画面测量 H.264 / HEVC 在 1080p、1440p、2880×1920、4K 的未限速编码吞吐，再对实际桌面快照重复测量回读、缩放和编码耗时。只保存合成视频，不保存桌面画面。

这是主机处理性能参考，不是动态端到端 120 fps 证明。测试结果包含均值和 P95；每帧预算为 8.33 ms。桌面快照复杂度低于许多真实场景，测试期间其他 GPU 任务也会影响结果。测试工具可独立运行，不重装服务；实际远控使用新增处理路径则需要安装本次 Windows 版本。

上游代码采用 MIT 许可证，见 LICENSE。交付不包含配对配置、密码、签名密钥或安装备份。
