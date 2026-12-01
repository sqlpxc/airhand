# 验证记录与证据边界

日期：2026-11-30。基线：v0.4.1，`27b5f4eadb6f611a8c332fb480e6d78cb8ff88dd`。

## 本贡献分支独立运行

Android release Kotlin / Java 编译通过，`testReleaseUnitTest` 与 `lintRelease` 执行成功：

| 项目 | 结果 |
| --- | --- |
| 单元测试套件 | 23 |
| 单元测试 | 178 |
| 测试失败 / 错误 | 0 / 0 |
| lint 错误 | 0 |
| lint 警告 | 21 |
| Gradle 结果 | BUILD SUCCESSFUL，4 分 32 秒 |

环境使用 JDK 17、Android SDK 35。本机通过本地 Gradle init script 将 NDK 版本适配为已安装的 27.1；没有修改上游构建文件。实际命令包含 `--no-daemon -I <local-build.init.gradle> :app:testReleaseUnitTest :app:lintRelease -x cargoBuild`。因此本次验证跳过 Rust JNI 构建，不是一次全新的完整 APK 构建；没有在此分支重新进行实体平板测试。

Windows 的 11 个活动源码文件与此前已验证、已交付实现规范化换行后完全一致。本次整理贡献没有重新构建 Windows 安装包或替换用户正在使用的服务。此前构建与硬件验证的证据范围如下。

## 与已交付实现的对应关系

活动源码共 23 个文件，其中 21 个规范化换行后与已验证版本完全相同；另外两个 Android UI 文件仅移除独立滚轮 PR 的导入和入口（及相邻空行）。对应关系和 SHA-256 见 [contribution-source-map.json](reports/contribution-source-map.json)。

官方应用身份、版本与更新配置保留 v0.4.1 原样。滚轮实现继续由 PR #75 单独审阅。`reference-toolkit` 保存已交付累积补丁的原始公开文件，包含独立应用身份；这是历史复现材料，不应再次应用在本分支上。

## 此前已交付累积版本的验证

- Android：185 个测试、24 套件通过；lint 0 错误、24 个警告；模拟器验证升级安装、启动与设置持久化。
- Windows：编码器 8 项通过、7 项 ignored，采集 14 项、管线 2 项、配置 14 项通过；前端 128 项与类型检查通过。
- 真实硬件专项：NVIDIA 上传缩放、紧密 NV12 编码、四种旋转、奇数尺寸、BT.709 颜色、交替帧无残留、运行中码率变化和混合显卡选择。
- 最终 release 诊断：20 个用例成功；8 段合成码流各 132 帧严格解码、尺寸与 BT.709 有限范围检查通过。见 [performance.json](reports/performance.json)、[decode-validation.json](reports/decode-validation.json) 和 [delivered-source-verification.json](reports/delivered-source-verification.json)。

这些是已交付累积版本的结果，不能全部计为当前贡献分支重新运行的测试。主机诊断重复处理桌面快照，不含完整持续采集、网络传输和平板显示，不能用其倒数替代平板实际帧率；用例 PASS 也不代表 120 fps。

## 用户实机反馈

用户明确反馈：**“平板120帧率已经测试，实际可以跑到100帧以上”**。设备为 Huawei MatePad 11.5S，用户确认运行 Android。该结果来自用户实测，未提供对应分辨率、编码、网络、时长或帧率指标来源；没有声称所有档位均稳定 120 fps。详见 [USER-TEST.md](USER-TEST.md)。

其他显卡、驱动、Android 设备与非 Windows 平台还需回归。这份贡献作为草稿参考实现提交，留待维护者审阅与取舍。
