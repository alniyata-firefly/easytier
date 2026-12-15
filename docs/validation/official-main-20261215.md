# 官方主线整合验证版（2026-12-15）

基于定制分支 `ec5dbb73`，整合官方主线 `01905ce1bb82722d67d58b0083342710faaadfa0`。保留定制 React 管理界面、设备身份、Token 注册、设备级 ACL、配置归属、暂停控制、接口选择、资源缓存与 SSE。此分支用于本地虚拟机验证，未发布或部署到生产。

## 功能范围

- UDP FEC 数据面、能力协商、丢包恢复、统计和回收；默认关闭，仅一端开启即可请求双向 FEC。KCP/QUIC 是否纳入分别配置。修改开关对新建连接生效。
- LZO 压缩，保留原有压缩与加密选项。
- 结构化 Magic DNS 区域、静态记录与运行时更新，系统 DNS 接管及退出恢复。
- IPv6 自动地址分配与地址池配置，保留固定虚拟 IPv6、IPv6 优先选路。
- Flags/FlagsPatch、显式 false/空列表/继承语义、端口转发备注及保存配置读回。
- 新版管理会话、通知、运行时同步、监听重绑、手动连接退避、发送背压及直连防环修复。
- 共享虚拟网卡、移动端多网络地址/路由汇总、Android 加密存储；保留定制 VPN 请求身份和取消清理。
- Web 与桌面端 React 配置入口、FEC 统计、双栈状态和中英文文案。

## 协议字段分配

不得直接使用官方同号字段覆盖定制字段。生成 Rust 与 TypeScript 均以本仓库 proto 为准。

| Message | 字段 | 编号 |
| --- | --- | --- |
| common.Flags | prefer_peer_relay / prefer_ipv6 | 44 / 45 |
| common.Flags | enable_udp_fec / enable_udp_fec_kcp / enable_udp_fec_quic | 46 / 47 / 48 |
| api.manage.NetworkConfig | 原定制扩展 | 保留 73–90；tld_dns_zone 保留 84 |
| api.manage.NetworkConfig | dhcp_ipv4_cidr / dhcpv6 / dhcp_ipv6_cidr | 91 / 92 / 93 |
| api.manage.NetworkConfig | dns | 94 |
| api.manage.NetworkConfig | enable_udp_fec / enable_udp_fec_kcp / enable_udp_fec_quic | 95 / 96 / 97 |
| web.HeartbeatRequest | support_auth_state / runtime_control | 12 / 13 |
| web.HeartbeatRequest | support_manual_routes_patch / support_dns_config_patch / support_port_forward_comments | 14 / 15 / 16 |

旧 tld_dns_zone 仍按配置存在性读回；结构化 DNS 不得在 protobuf JSON 转换中丢弃。

## 回归发现并修正

- 已关闭的缓存连接被重新选中，导致健康连接无法接替。
- 定制配置投影漏掉接口选择等扩展，导致同步不能收敛。
- 新版数据库/AuthSession 接口变更导致会话、SSE 和读回路径不匹配。
- 手动重连的大型 Future 在未优化构建中叠加占用线程栈；按连接阶段堆分配，默认栈复测。
- 监听任务退出未减少运行计数。
- 无 TUN 收包任务取消后未等待释放接收锁。
- Android 共享 TUN 的文件描述符所有权、取消安装及剩余成员状态判断。
- React 多实例依赖与新增 DNS/FEC/IPv6 字段在编辑、序列化和读回链路中的遗漏。

## 验证边界

使用 QEMU TCG 隔离虚拟机，内部测试网段与生产不相连。测试内核、命名空间、TUN、网桥、D-Bus 和工具依赖随验证镜像提供。TCG 结果用于功能回归，不代表硬件性能。

Linux 核心、管理服务、React Web/桌面构建及移动端状态机执行测试。移动端条件编译检查不能代替 Android NDK 构建和真机验收；Windows 服务、Android 安装升级和签名保留仍需对应平台验证。生产数据库迁移需在实际数据库副本上单独演练，不能由空库测试推断完成。

## 本地验证结果

- 核心完整特性测试：1,379 通过，0 失败，1 忽略；默认线程栈。
- 客户端选定测试集：完整一轮 525 通过、3 失败、5 忽略。3 项分别在补齐 WireGuard/NAT 测试模块、显式指定 UPnP 夹具上联、单独复测 D-Bus 时序后通过。50ms D-Bus 用例在并发 TCG 负载下存在偶发超时；不将重跑描述为一次全绿。
- 额外真实网络验证：TCP 三节点 IPv4/IPv6、仅单端开启 FEC 的 UDP 双栈三节点、UPnP 映射到直连与路由收敛、WireGuard 门户在线期间凭据节点重连。
- 服务端 397 项：一轮 392 通过、2 失败、3 忽略；2 项修正监听计数及会话接管夹具后分别复测通过。
- React 配置/API 单元测试 49 通过；浏览器配置回归 6 通过；新增 FEC/LZO/IPv6/DNS 的 Web/桌面实际控件保存通过。
- 桌面/移动端 JS 回归 157 通过；Android TUN 请求所有权独立回归 10 通过。
- Linux Web/Core/CLI 构建、嵌入前端、桌面 Rust 检查、Web/桌面类型与资源构建通过。
- 本地预览虚拟机实际登录、设备 Token 注册、两个客户端在线，以及 FEC/LZO/IPv6/DNS 配置保存和下发到 applied、running 状态通过。

未执行完整三节点参数矩阵和外部公网 DNS 测试。忽略项包括旧版本互通和需专用启动器的用例。未做真实硬件吞吐量测试。
