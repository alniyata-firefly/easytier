# EasyTier 定制版回归测试方案

从仓库根目录运行。测试基线为 9d978ac8，覆盖定制控制器、协议、核心和客户端。网络测试默认使用 Zstd，每次创建临时证书和测试机，关机后仅保留结果。网络矩阵的 full 只代表网络回归完成。发布验收还需要源码测试、迁移和平台验证。

## 日常入口

```bash
V=scripts/validation
OUT=$(mktemp -d)
echo "$OUT"
python3 "$V/source.py" checks --out "$OUT/checks"
python3 "$V/run.py" smoke --out "$OUT/smoke"
```

第一次准备 Linux x86_64 测试机需要 Python 3.11+、仓库指定 Rust 工具链及原生构建依赖、Go 1.24.4+、GCC、OpenSSL、cpio、BusyBox、iproute2、iputils-ping、kmod、xz、zstd、QEMU x86_64。内核需可读，含 netns、TUN、veth、netem 和 IPv6，模块与内核匹配。默认用 uname -r，可传 --kernel 6.12.121+deb13-amd64。VM 使用 TCG、4 vCPU、2 GiB、无物理网卡、无外联和宿主磁盘。默认并行 2 台。首次编译需要依赖缓存或联网。前端需按仓库锁文件装好 pnpm 依赖和 Playwright Chromium。

```bash
# 查看源码套件的实际命令，不执行
python3 "$V/source.py" checks rust ui sdk controller linux-vm --list
# 按需执行，建议每个范围使用独立结果目录
python3 "$V/source.py" rust --out "$OUT/rust"
python3 "$V/source.py" ui --out "$OUT/ui"
python3 "$V/source.py" sdk --out "$OUT/sdk"
# 以下两条在可销毁的 Linux 客户机内运行，--isolated 只确认环境，不负责创建隔离
python3 "$V/source.py" controller --isolated --out "$OUT/controller"
python3 "$V/source.py" linux-vm --isolated --out "$OUT/linux"
# 网络回归，默认从当前源码编译锁定的 Release，自动复用 Cargo 缓存
python3 "$V/run.py" full --out "$OUT/network"
# 也可复用已构建的同架构可信二进制，传入 core 和 cli 两个路径
python3 "$V/run.py" business --compression Lzo --core target/release/easytier-core --cli target/release/easytier-cli --out "$OUT/lzo"
python3 "$V/run.py" loss --compression None --out "$OUT/no-compression"
# 不重跑虚拟机，重新校验已有完整日志并生成报告
python3 "$V/report.py" "$OUT/network"
```

每个 --out 必须是新目录。不要在开发宿主、生产网关或控制器直接运行需要系统网络权限的集成测试。linux-vm 依赖 root、独立测试盘、D-Bus、iproute2、iptables-legacy 及 NAT 模块、miniupnpd、WireGuard、可用的 /run/netns 和 /var/run 链接。外网 DNS 相关用例需单独受控网络。控制器用临时数据库，先构建嵌入式前端，禁止指向现网。浏览器或旧版二进制用例需要的地址和文件以各测试的环境变量为准，缺少时记为阻塞。

## 执行范围和优先级

|变更或节点|必须运行|核对重点|
|---|---|---|
|每次提交|checks、受影响模块、smoke|测试工具自检、打包、移动端租约、双栈与无损伤收发|
|协议、Rust、压缩、加密|rust、linux-vm、full，修改算法时对三种压缩各跑一轮|字段编号、协商、独立解码、错误包边界、旧版本互通、吞吐和额外字节|
|打洞、传输、路由|linux-vm、business、loss|IPv4/IPv6、单端 FEC、UDP/TCP、UPnP、对称 NAT、中继切直连、断线重连|
|控制器、数据库、ACL|rust、controller、ui、迁移演练|权限、会话、幂等下发、重启恢复、数据一致性|
|Web、GUI、移动端|ui、controller、对应平台真机|主题、国际化、设备状态、VPN 授权、路由及 DNS 恢复|
|SDK、FFI、WASM|sdk、受影响平台构建及调用方验收|ABI、协议生成、生命周期、取消、内存释放|
|合并上游或发布候选|全部适用范围、升级回滚、平台真机、长稳|缺项逐项记录，禁止仅凭网络矩阵签发|

checks、rust 等对应 [源码入口](../../scripts/validation/source.py)。checks 包含 Android 租约单元测试，不代表 Android 真机通过。rust 沿用 ci/check_runtime.py 并补压缩和 FEC 专项。linux-vm 联合构建四个 Rust 包以统一特性，单独运行 easytier-core 默认特性会漏测。每次保留实际的通过、失败、忽略、过滤和空选择器数量，历史测试总数不作为固定目标。

## 网络回归矩阵

|入口|工作量|测量对象|
|---|---|---|
|smoke|1 台，关闭和开启 FEC 各一组|双栈 ping、无丢包下单业务、并发、帧负载|
|business|12 台业务机次和 2 台代理机次|6 场景 × 2 种顺序 × 2 种 FEC 状态，另跑 KCP 与 QUIC 代理各两组|
|loss|4 台，71 轮，149000 个业务包|单向随机和突发丢包，3 个短测种子及 1 个长测种子|
|full|18 台机次|business 与 loss 的并集|

- 业务双向分别注入 5 ms 固定延迟、固定延迟加 5% 或 10% 随机丢包、5% 平均连丢 4 包、15 ± 7 ms 抖动和 15% 乱序、抖动乱序叠加 10% 丢包。两轮交换 FEC 顺序和种子。记录实际 qdisc。TCP 通过 TCP_INFO 统计发送端重传。HTTPS 校验证书、HTTP/3 强制协商、KCP 关闭自身冗余，各传 256 KiB 伪随机内容，逐字节校验。内置 TCP 代理另查核心连接计数。
- 模拟游戏每轮 300 个 96 B IPv6 UDP 回显，100 Hz，50 ms 截止。DNS 为每轮 600 个 IPv4 A 查询，200 Hz，100 ms 截止，固定内网应答器。混合场景同时启动上述六种业务，短流先结束。显示按时率及返回样本 p95，超时和丢失均不算按时。
- 模拟视频与桌面每轮各 180 帧，60 fps，UDP 分片 1200 B，每帧全部分片到达才算完整，记录 16.7/50/100 ms 三档。未含真实编解码、渲染、互联网 DNS 和游戏服务器。
- 抗丢包测试每包 1200 B，间隔约 3 ms。单向随机 0、1、3、5、6、7、8、9、10、12、15、18、20、25、30、40、50%。突发用 Gilbert-Elliott，b2、b4、b8 为 5% 平均连丢 2、4、8 包，b10x4 和 b2x4 分别为 10% 和 2% 平均连丢 4 包。每档 3 × 1500，另在 1、3、5、8、10% 各补 10000 包。FEC 恢复、业务丢失和外层丢包独立记录。

## 需要人工或专用环境的验收

下表为每次大版本的验收清单。当前网络脚本不自动完成这些步骤。

|编号|准备和操作|通过依据|
|---|---|---|
|P01 协议|用定制旧版与候选版交叉编码 Flags、NetworkConfig、Heartbeat，覆盖缺省、false、空数组和旧字段；与原版冲突字段单列|字段不漂移，旧端能力不足时明确拒绝或降级，不能静默错配|
|P02 迁移|在隔离库导入脱敏旧数据，记录设备 ID、ACL、所有权、网络和修订，升级两次，再在副本演练恢复旧库与旧二进制|迁移幂等，原设备身份保持，恢复后数量和关键字段一致|
|P03 控制器|双租户两客户端，下发相同修订、乱序修订、暂停后重启、Token 撤销和设备换绑，注入一次下发失败|同配置不重复重建，过期修订不覆盖，暂停保持，撤权及时生效，重试后双方实际配置与状态一致|
|P04 ACL|两端和子网网关组合，按设备默认允许和拒绝，覆盖 IPv4/IPv6、CIDR 边界、TCP/UDP 端口边界、转发及撤销|允许流量可达，拒绝流量零穿透；用端到端结果验证，不能只看 applied|
|P05 网络|隔离三节点，切断直连、恢复 NAT、切换优选出口、单端启用 FEC、MTU 边界、固定地址与 DHCPv6、Magic DNS 和系统 DNS 还原|无环路，无错误出口，控制会话能恢复，旧连接释放，停机后路由和 DNS 还原|
|P06 管理界面|登录、刷新、SSE 断开重连、撤销会话、采集失败再恢复，检查设备及服务器日志、双主题、中英文、窄屏和桌面|无越权、无敏感日志、资源不闪空、刷新后配置可回读，预览字段不进入生产|
|P07 平台|Windows 安装和服务重启、Linux systemd、macOS/iOS 权限、Android VPN 授权和拒绝、切网、锁屏、快速启停、同 UUID 重建、多网络共享 TUN|检查系统接口、实际流量和状态一致，旧句柄不影响新连接，无残留接口；按发布目标验证签名和安装升级|
|P08 长稳|同一物理平台固定版本、并发、硬件和种子，分别跑空闲、满载、断网恢复；建议 24 小时，每分钟采集 RSS、FD、CPU、字节、重连和恢复时间|解释所有异常增长及中断；按相同有效负载比较 CPU、带宽和时延，不能用 TCG 数字宣称物理机性能|
|P09 发布|对照构建工作流，核对 Core、CLI、Web 内嵌资源、GUI、SDK、版本标识、许可证、签名和 SHA256，离线启动一次|制品可独立启动，来源可追溯，不含密钥、日志、调试数据库或演示账号|

## 结果与判定

源码结果见 status.json 和分步日志。网络结果见 run.json、原始控制台日志、RESULTS.md、business.csv、proxy.csv、loss.csv。版本以实际二进制的 --version 和 SHA256 为准。使用预编译文件时工作区提交号不等于二进制版本。原始日志限本地保存，对外分享前脱敏。

业务 CSV 前六列是轮次、场景、FEC、类别、负载、业务。SMALL 后续为总数、有效应答、迟到、p50/p95/p99 毫秒。BULK 为秒、Mbps、TCP 重传（其他类型占位 0）、错误。FRAME 为包总数、收到包、帧总数、完整帧及三个时限内完整帧数。代理 CSV 的 extra_fec 为内置代理的额外开关。报告里速率、重传和 p95 均取轮次平均，差值为当前减基线，按时率差值单位为百分点。

功能门槛包括完整日志、场景正确、样本齐全、传输内容匹配、无损伤单播完整送达和代理路径确认。失败需保留原始记录，单独复测不能覆盖整轮失败。权限穿透、数据损坏、崩溃、升级不可恢复阻止发布。环境缺失或未执行标为未验证。

性能对照使用 scripts/validation/baseline 下的 9d978ac8 历史 CSV。不同算法、构建选项、并行度或机器的差异只做观察。发现回退时固定参数交替复跑至少三轮，对比中位数和尾延迟，确认原因后再决定是否更新基线。不得自动覆盖基线。每次报告另附未测项、失败复现命令、回滚方案和发布结论。
