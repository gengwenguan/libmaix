# 协作约定

## Git 与同步

- 仓库为 `gengwenguan/libmaix`。本地只编辑、构建、验证，不直接 commit/push。
- 用户要求提交时，将核对后的文件同步到 MI6 的
  `/home/android/work/libmaix` Git 工作区，在 MI6 提交和推送，再让本地从 origin 拉取。
  该 Git 目录尚未建立时，先核对远端和分支再建立正常 checkout。
- `/home/android/work/libmaix-auth-build` 等构建镜像不作为提交仓库；
  V831 的交叉构建环境与 MI6 Git 提交目录分开维护。
- 同步和提交前检查两端状态、分支与 HEAD，不覆盖已有未提交修改；
  按文件清单传输，删除逐项核对，不复制 `.git`、缓存、设备配置、证书、密钥或录像。
- 沿用 MI6 维护者身份；缺少仓库身份时只在提交命令环境传入
  `GIT_AUTHOR_*`、`GIT_COMMITTER_*`，不修改全局 Git 配置。
- SSH 复用已有授权；真实设备地址和凭据不写入源码、文档或示例。
- 关联个人项目 camera-hub、ai-control-agent 使用同样的提交同步流程。

## camera-rust

- 主要应用位于 `examples/camera-rust`；遵循其既有 V831 构建与运行方式。
- 设备 TLS 私钥保存在设备本地，运行材料不随源码同步。
- 原始日志、截图与验证产物放仓库外，公开示例脱敏。
