# 域名与 HTTPS 接入

在 camera-rust Web「设置 → 域名与 HTTPS（可选增强）」填写：

| 配置 | 示例 | 说明 |
| --- | --- | --- |
| Hub HTTPS 地址 | `https://hub.example.com:8443` | 仅 origin，不带路径、查询或账号密码 |
| 证书管理 Token | 从 Hub DDNS 页面复制 | 已保存时留空保持原值 |
| 子域名标签 | `camera-01` | 不填写主域或 URL；主域从受保护 info 获取 |

保存后自动读取 Hub 管理主域，检查本机与 Hub 同一家庭公网 `/64` 的稳定 IPv6，
生成 CSR、登记 DNS 并领取证书。设备身份与实际 IID 自动获取，不使用 MQTT 上报的
任意 IPv6 地址作为身份。临时、DAD 未完成、已弃用和 ULA 地址不参与登记。
如果 Hub 的稳定地址确实分配在本机，自动复用 Hub device_id。

证书客户端与媒体上传配置相互独立，媒体 WebSocket 不携带证书 Token。
HTTPS 和 WSS 继续使用现有 443、8444、8445 监听和 TLS 热更新；
没有改变媒体接口。首次无证书时使用原 HTTP 设置入口，已有证书时沿用 HTTPS 跳转。
证书校验包括完整链的公共 CA 信任、域名、有效期、本机公钥和规范链版本。
安装失败保留原生效上下文，后台重试；401 停止尝试，更新 Token 并保存后恢复。
Hub 的 `management.error` 和 `retry_at_epoch` 展示签发/续期异常及下一次尝试，
与当前 HTTPS 是否可用分别判断。设备遵循 Hub 的真实等待时间（最长一天），
配置或稳定地址变化仍能提前唤醒。有效旧证书不因续期失败停用；
过期或未生效缓存不加载，运行中证书过期后拒绝新 TLS 连接，已有媒体连接不主动关闭。

`state/tls/device-service.json` 保存配置、随机设备 ID、登记修订和安装回执，
`state/tls/device-key.pem` 保存本地私钥，权限为 0600。这些运行文件不能提交或复制到其他设备。
可读取原 `bundle.json` 时复用其中的本机私钥，之后永久停止旧 WebSocket 私钥包的接收。
新通道只从 Hub 领取链，不领取私钥；证书换新时新连接使用新上下文。
权威 `bundle.json` 仍是设备本地断电恢复材料。

「停止同步」清空接入配置，保留本机密钥和已经安装的证书。Hub 中的登记需要管理员
在 DDNS 页面暂停或删除；删除最后一个引用才清理自动管理的 DNS 记录。
停止同步不会自动重新启用旧私钥下发。

管理接口 `GET/POST /api/device-certificates` 位于现有管理员 Cookie 授权之后，
POST 检查同源；GET 返回配置摘要和状态，不返回 Token 或私钥，响应禁止缓存。
GET 增加 `https_active`，根据运行中证书的实际有效期计算；
`status.management_error`、`status.retry_at_epoch` 是 Hub 最近一次返回的管理状态。
共享 C++ Web 在没有该接口时隐藏此项。

本地验证可以运行：

```sh
cargo +1.94.1 check --target aarch64-apple-darwin
cargo +1.94.1 test --target aarch64-apple-darwin --lib device_certificates::tests
```

其他宿主使用自己的 Rust host target。宿主 native stub 无法验证真实 TLS 安装与媒体行为。
V831 验收需构建实际目标并检查 DNS、首次签发、HTTPS/WSS 握手、重启恢复和续期。
构建与源码同步沿用本仓流程，私钥、Token 和设备运行资料不随源码传输。

2026-12-07 已完成 ARM 实机交叉构建并部署程序及三份 Web 资源。
执行文件哈希与构建输出一致，原业务配置与 TLS 私钥保留，媒体引擎继续运行。
实际 HTTPS 配置接口通过管理员 Cookie、POST 同源及 no-store 验证；
保存三字段后，`device-key.pem` 与原私钥哈希一致，旧私钥下发能力停用。
首次领证与安装回执通过；443、8444、8445 的受信任 TLS 叶证书与安装链一致，
CSR 公钥指纹匹配，WSS 实况和音频连接收到媒体数据。
进程重启恢复三字段配置与原有效证书，新链成功热更新。
实机首次签发发现 rcgen 默认 CN 不符合 CA 域名要求；客户端现将 CN 和单一 DNS SAN
均设置为目标域名。11 个证书相关 Rust 用例通过，包含 CSR subject、SAN 和公钥回归。
本轮复用原有 AAAA，新自动记录增删、实际断电恢复、前缀变化和到期续期未做实机验收。

2026-12-08 已部署续期错误展示和 TLS 有效期修正版，28 项宿主 Rust 用例与 ARM 构建通过。
实机执行文件和 Web 资源哈希一致，原配置与私钥保留；可信 HTTPS/WSS 和视频/音频帧复验通过。
过期缓存、到期边界及续期失败反馈由本地用例覆盖，未以过期证书替换实机材料。
