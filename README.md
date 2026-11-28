# lx-slint-lab — Slint 壳实验（验证老车机 GPU / 输入法 / 内存）

**实验目标**：用最小播放闭环验证「纯 Rust 重写 lx-music-mobile」路线的三个风险点，再决定是否全量推进。
RN 主仓（`F:\lx-music-rust`，v1.9.x）**继续独立维护**，本实验不影响其发布。

## 架构

```
Slint UI（ui/app.slint，本地列表+播放页+诊断条）
   │  callbacks / invoke_from_event_loop
   ▼
src/app_state.rs（tokio runtime 桥接，500ms 轮询回推状态）
   │  直接函数调用（path 依赖）
   ▼
rust-core/crates/player（cpal 输出 + Symphonia 解码，复用自 lx-music-rust）
   └── rust-core/crates/common（MusicInfo/PlayState 等类型）
```

不经过 JNI（桌面/Android 都是纯 Rust 进程内调用）——这正是与 RN 壳的本质区别。

## 构建

前置网络：cargo fetch 若报 "transfer too slow"（系统死代理干扰 libcurl），用 `NO_PROXY='*' CARGO_HTTP_TIMEOUT=300 CARGO_NET_RETRY=10` 前缀强制直连。
仓库自带 `.cargo/config.toml`（sparse registry）。

### 桌面（Windows，快速迭代 UI/逻辑）

```bash
cargo run --example desktop              # femtovg(GL) 渲染
cargo run --example desktop --features force-software   # 强制软件渲染对照
```

### Android（cargo-apk2，出车机可装 APK）

```bash
# 安装打包工具（一次；全局 git registry 问题时加 sparse 覆盖）
cargo install cargo-apk2 --locked --config 'source.crates-io.registry="sparse+https://index.crates.io/"'

export ANDROID_NDK_ROOT="C:/Users/Administrator/AppData/Local/Android/Sdk/ndk/26.1.10909125"

# arm64（新式车机）：skia 有官方预编译包，直接出
cargo apk2 build --target aarch64-linux-android --release --lib
# 产物：target/release/apk/lx-slint-lab.apk（实验自签 keystore exp-release.jks）

# armeabi-v7a（32 位老车机，SPRD SL8541 即此类）：
# ⚠️ 本机编不了（见下方「v7a 说明」），用 CI：推到 GitHub 后 Actions 自动出包
gh workflow run build-android.yml   # （需先配好远端仓库）
# 本地硬要试需满足：python3 + ninja + ANDROID_NDK + NDK clang 在 PATH +
#   稳定可达 chromium.googlesource.com 的网络（skia 第三方依赖同步走谷歌源，本机卡死在这）
```

注意：
- `--lib` 必须加（否则 cargo-apk2 会把 examples 误当打包产物）
- Slint 1.19 Android 后端（android-activity）**无条件依赖 Skia**（内部用 slint::android::init），
  无法换 femtovg-only；软件渲染对照靠 `--features force-software` 重打包
- 实验签名 keystore（`exp-release.jks`，口令 lxslab123）**已随仓库提交**：这是本项目专用的一次性
  自签密钥（非正式版 SevenZeroMeowTeam 密钥），入库是为了 CI 预览版签名稳定、可覆盖安装；
  不要用它签任何正式发布物

### CI 自动预览版

推送 `main` 即自动触发（`.github/workflows/build-android.yml`）：
arm64 + v7a 双架构构建 → 发布 **prerelease**（tag `v0.1.0-preview.<run_number>`，附双架构 APK）。
v7a 的 skia 源码编译约 20-40 分钟，arm64 较快。

**v7a 说明（2026-11-24 实测）**：rust-skia 上游不发布 armv7 预编译包（404）→ 必须源码编译。
本机已打通的部分：python3/ninja 可用、`ANDROID_NDK` + NDK clang 上 PATH + `CC_armv7_linux_androideabi=armv7a-linux-androideabi21-clang.cmd`（ring 用旧式 triple 编不过）、skia 源码包解压需给 registry 内 `download.rs` 打 symlink→copy 补丁（Windows 无 SeCreateSymbolicLinkPrivilege；开发者模式对 Rust std 无效）。
最终卡点：**skia 第三方依赖同步走 chromium.googlesource.com，本机网络静默失败**——故 v7a 走 CI（见 `.github/workflows/build-android.yml`）。

### 安装到车机

```bash
adb install -r target/release/apk/lx-slint-lab.apk
# 日志：adb logcat -s lxslab
# 性能覆盖层（FPS 帧时间）：SLINT_DEBUG_PERFORMANCE=full_speed（需在代码里设置环境变量后重打包）
```

## 车机验证清单（三个风险点）

> 目标设备参考：SPRD SL8541 / Android 6（API 23）/ armeabi-v7a / 1GB RAM / 应用堆 128MB

### ① GPU 渲染（femtovg GL → 软件渲染兜底）

- [ ] 默认构建（femtovg/GL）能否正常出画面？老 Mali/Adreno GL ES 2.0 兼容性
- [ ] 列表 100+ 首时滚动是否流畅（对照桌面）
- [ ] 进度条拖动跟手性
- [ ] 若 GL 黑屏/花屏/严重掉帧 → 构建 `--features force-software` 软件渲染包再测：
      CPU 占用可接受（车机 SoC 弱，关注 10% 列表滚动帧率）
- 观测：底部诊断条显示当前 renderer；帧率问题可用 `SLINT_DEBUG_PERFORMANCE=full_speed`（启动环境变量）

### ② 中文输入法（搜索是核心路径，egui 在此出局）

- [ ] 点「过滤」输入框：软键盘是否自动弹出
- [ ] 中文拼音能否正常组合上屏（候选→上屏→过滤列表实时刷新）
- [ ] 拼音组合期间列表是否被中间态拼音误过滤（组合串 handling）
- [ ] 「路径」输入框：数字/斜杠输入、光标定位、长按删除
- [ ] 横屏+软键盘弹出后布局是否被压缩遮挡

### ③ 内存（1GB 车机的生死线）

- [ ] 冷启动后诊断条 RSS（对比 RN 壳同设备的内存水位，参考值：RN 壳总进程 200MB+）
- [ ] 播放中 RSS 增量（解码缓冲）
- [ ] 1000+ 首列表全量加载后 RSS 增量（VecModel 全量持有，Slint ListView 只实例化可见项）
- [ ] 扫描 5000 首上限压力
- [ ] 对照：`adb shell dumpsys meminfo net.de5.lxslintlab`（Native + Graphics 分项）

## 已知边界（实验故意不做）

- **存储权限**：Android 6 运行时权限未做请求 UI——首次使用先到系统设置给本 App 授存储权限，
  或看诊断条/状态栏的「路径不存在或不可读」提示。正式版会用薄 Kotlin 层处理。
- **MediaSession/后台服务/音频焦点**：未做——息屏/切后台会停播，属预期。
  正式版方案：薄 Kotlin 前台服务 + JNI 桥（见推荐架构）。
- 在线音源/歌词/主题/i18n 均不在闭环内；播放列表整表重建（无增量）。
- 进度条拖动期间轮询会轻微跳变（Slint Slider 无 pressed 状态暴露，正式版可自绘）。
- 未签名 debug APK，勿分发。

## 判定标准（Go / No-Go）

| 风险点 | Go 条件 | No-Go 信号 |
|---|---|---|
| GPU | femtovg 正常渲染且滚动流畅；或软件渲染帧率可接受 | 两种渲染都不可用/严重掉帧 |
| IME | 软键盘弹出 + 拼音上屏 + 过滤实时 | 键盘不弹/组合输入丢失字符且无 workaround |
| 内存 | 冷启动 RSS 显著低于 RN 壳（目标 <100MB）；播放稳定无 LMK 被杀 | 与 RN 壳相当或更高 |

三项全 Go → 规划全量推进（UI 全套重写 + 薄 Kotlin 系统层 + 音源 QuickJS 嵌入）；
任一 No-Go → 回退「RN 壳 + rust-core 持续优化」路线（现 v1.9.x 维护线不变）。
