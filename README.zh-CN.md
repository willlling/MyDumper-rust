# MyDumper-rust

**简体中文** | [English](./README.md)

`myloader-rs` 是用 Rust 独立实现的加载工具，仅支持一小部分 MyDumper 目录备份。
文件命名约定和阶段顺序来自 [MyDumper 项目的恢复阶段文档](https://mydumper.github.io/mydumper/docs/html/restore_stages.html)。
这是非官方实现，仅覆盖 MyLoader 的部分阶段。
## 选择备份和恢复模式

两端应使用匹配版本的 MySQL 8，备份须可信且保持不变。普通恢复需要全新、独占的空实例。每份备份选择一种模式。

| 需求 | 模式和限制 |
| --- | --- |
| 同库外键、依赖视图与行触发器共存 | 两端均用 [`--objects`](docs/objects.md)。串行处理整数列 InnoDB 表，支持复合键、循环引用。加载并核验历史行后才安装触发器。 |
| 单独的分阶段格式 | 两端使用相同的单个选项。[`--foreign-keys`](docs/foreign-keys.md) 处理外键，[`--views`](docs/views.md) 处理投影视图和可选外键，[`--triggers`](docs/triggers.md) 处理行触发器且不支持压缩。 |
| MyISAM、MEMORY 与 InnoDB 共存 | 冻结 DDL 和授权后使用 [`--lock-tables-ddl-frozen SECONDS`](docs/locked.md) 阻塞写入并串行导出。在空实例上用 `--restore-locked-exclusive` 恢复。排除外键、视图、触发器、例程和事件。 |
| 受限例程和事件 | 使用独立的 [`mydumper-programs`](docs/programs.md) 完整归档，或仅导出程序并在恢复时核验预先加载的表。需要原定义者，关闭事件调度器和 binlog。排除外键、视图和触发器。 |
| 加快普通原生恢复 | [`--batch-native`](docs/batch-native.md) 合并相邻插入，每批独立提交。失败后丢弃目标实例。 |
| 原生 InnoDB 分块续传 | [先用 `--resumable`，再用 `--resume`](#断点恢复原生-innodb-数据分块)，保留同一份回执和独占目标。DDL 无法续传。 |
| 已有其他库的实例 | [`-B` 改名恢复](docs/remap.md)，使用未占用的新库名。仅限受支持的原生 DDL 和回环 TCP。 |
| 追加至已有且定义匹配的 InnoDB 表 | [`--append-native`](docs/append.md) 通过回环 TCP 独占目标，所有分块共用一个事务。提交结果未知时切勿重放。 |
| 替换指定 InnoDB 表 | [`--replace-tables`](docs/swap.md) 要求仅开放私有套接字，显式确认实例身份，并指定未占用的暂存名和原表保留名。切换结果未知时先核实。 |

### 连接和认证

详见[连接选项](docs/connections.md)。TCP 仅允许 `127.0.0.1` 省略 CA。提供 CA 即启用 `--ssl-mode=VERIFY_IDENTITY`，拒绝其他 TLS 模式。
原生 TLS 只信任显式提供的根证书，服务器证书的 SAN 须匹配。双向认证须同时指定客户端证书和私钥。
`--socket` 使用绝对路径，不能与主机、端口或 TLS 参数混用。

* 导出读取 `MYDUMPER_USER` 和 `MYDUMPER_PASSWORD`。原生恢复（续传、触发器、组合对象和存储程序）读取 `MYLOADER_USER` 和 `MYLOADER_PASSWORD`。改库名、追加和替换表必须使用目标端环境变量。
* 普通、批量、外键、视图和锁表备份的恢复使用 Oracle MySQL 8 的 `mysql` 客户端，凭据用 `--login-path NAME` 或私有 `--defaults-file FILE` 二选一。除改库名、追加和替换外，也可用权限为 0600、含用户名和密码的 `[client]` 文件替代环境凭据。源端和目标端分别配置，连接键不能重复。

## 用 mydumper-rs 导出单个数据库

[组合对象](docs/objects.md)使用各自含连接地址和原定义者账号的私有文件。冻结 DDL 和授权。
离线阶段校验文件与依赖，添加约束时由 MySQL 检查孤儿行。失败后应丢弃整个目标实例，包括已提交的 DDL 和行。

```sh
cargo build --locked
target/debug/mydumper-rs combined --database shop --defaults-file /private/source.cnf --rows-per-file 500 --compress zstd --objects
target/debug/myloader-rs combined --dry-run --objects
target/debug/myloader-rs combined --execute --defaults-file /private/target.cnf --objects
```

以下回环连接示例适用于普通表。

通过本机回环 TCP（不使用 TLS）连接可信、隔离的 MySQL 8 源实例，在私有且可写的父目录下指定全新的输出目录。
通过环境变量提供 MYDUMPER_USER 和 MYDUMPER_PASSWORD，例如在 Bash 中关闭命令跟踪后按下例操作。
示例假定源实例可随时丢弃，端口为 3306。

```bash
set +x
read -r -p 'Source user: ' MYDUMPER_USER
read -rs -p 'Source password: ' MYDUMPER_PASSWORD
export MYDUMPER_USER MYDUMPER_PASSWORD
cargo run --locked --bin mydumper-rs -- backup --database shop --port 3306 --rows-per-file 10000
unset MYDUMPER_USER MYDUMPER_PASSWORD
cargo run --locked -- backup --dry-run
# 仅在按下文说明准备好独立的空白目标实例后执行
cargo run --locked -- backup --execute --port 3307 --login-path restore_demo --threads 2
```

默认不压缩。按上例设置源端环境变量后，在正整数行数上限之后、所有并行选项之前指定一种压缩算法。
仅在获准获取下文所述的全局读锁时使用并行示例。

```bash
cargo run --locked --bin mydumper-rs -- backup-gz --database shop --port 3306 --rows-per-file 10000 --compress gzip
cargo run --locked --bin mydumper-rs -- backup-zst --database shop --port 3306 --rows-per-file 10000 --compress zstd --threads 2 --allow-global-read-lock
cargo run --locked -- backup-zst --dry-run
```

两种算法均支持串行导出、多表并发导出和 `--split-primary-key`。
每个正在工作的写入器都会缓冲 SQL，并将每份结构定义或每个数据分块以流式方式写入独立文件。
封存前，每个文件都要完成写入、刷新缓冲区并同步到磁盘。Zstd 输出包含帧校验和。
压缩选项不影响恢复命令。

请按示例顺序指定选项，行数上限必须为正数。默认情况下，Rust 的 mysql 驱动使用一个连接，
开启一个带 WITH CONSISTENT SNAPSHOT 的只读 REPEATABLE READ 事务，对每张表执行一次流式 SELECT。
即使有并发 DML，所有 InnoDB 行读取也共享同一快照。全程禁止 DDL 和权限变更。
SHOW CREATE、对象发现和 AUTO_INCREMENT 计数器不在行快照范围内。如需计数器也一致，还要暂停写入。
内存用量取决于最大行（含十六进制展开）、结构元数据和文件数量。每行生成一条 INSERT。
语句大小应在客户端和服务端的数据包限制以内。分块按源端扫描顺序回放，每次运行的顺序可能不同。空表只有 DDL。

如需[以较少权限进行单会话导出](docs/snapshot.md)，请在可选的压缩参数之后追加
`--no-locks` 或 `--backup-lock`。两种模式均不支持并行读取。后者需要 BACKUP_ADMIN 权限，允许 DML。

默认导出和并行导出都需要直接授予全局 SELECT、TRIGGER 和 EVENT 权限，以确保元数据可见。
这些权限范围很广，请使用隔离的测试账号，不得有部分权限撤销或对象过滤。
两端服务器版本应匹配，库名须区分大小写。请使用普通、相互独立的 InnoDB 表，库名、表名和列名均须符合下文的 ASCII 命名规则。
如需[分阶段恢复原生备份中的外键](docs/foreign-keys.md)，导出和恢复时均需显式指定 `--foreign-keys`。
默认拒绝视图、触发器、事件、存储例程、外键、其他存储引擎和不支持的列类型。
原生备份支持[显式不可见列和部分 VIRTUAL、STORED 生成列](docs/derived.md)。不可见列要求 MySQL 8.0.23 及以上版本。生成表达式限有符号整数或 DECIMAL 上的精确算术。目标端须关闭自动生成不可见主键。
备份不包含服务器账号、授权、外部表空间及其他服务器配置。
DDL 复制自 SHOW CREATE，必须可信且可移植到目标端。

支持 NULL、整数类型（含无符号）、DECIMAL、采用 [latin1、utf8mb3、gbk](docs/charset.md)
或 utf8mb4 的 CHAR/VARCHAR 和 TEXT 系列、BINARY/VARBINARY 和 BLOB 系列、
DATE、DATETIME、TIMESTAMP、TIME、[JSON、BIT、YEAR](docs/native-types.md) 和 [FLOAT、DOUBLE、ENUM、SET](docs/exact-types.md)。
浮点值须有限，拒绝负零和显式指定小数位。ENUM 使用非零序号，SET 使用位图。读写这些类型请同时升级两端工具。
文本和二进制值使用十六进制字面量。下述空间类型子集以外的其他类型、其他文本字符集及不支持的 EXTRA 属性会导致导出失败。

### 空间列

[MySQL 8 原生空间类型子集](docs/spatial.md)保留完整几何字节、SRID 0 和 4326、NULL 和空间索引。
支持在空实例上普通恢复、批量恢复和断点续传。改库名恢复和自定义空间参考系不受支持。

### 跨时区迁移日期和时间数据

沿用原生备份命令并使用新目录。文件名和清单校验方式不变，已有备份仍可读取。
备份失败后请从源端重新导出。切勿删除 `dump.partial` 或编辑 SQL 文件头。

每个快照读取器都在事务开始前将会话时区设为 `+00:00`。
恢复时，每张含日期或时间列的表都在 UTC 下执行来自 SHOW CREATE 的建表语句并加载所有数据分块，即使它们使用各自独立的 mysql 客户端。
建表 DDL 还会为该会话显式启用 `explicit_defaults_for_timestamp`。无需更改服务器全局时区或主机时区。
TIMESTAMP 保留同一时刻（包括常量默认值），显示的本地日期可能变化。
DATE 和 DATETIME 保留日历字段，TIME 保留带符号的时长，小时数可以超过 23。
支持 0–6 位小数秒、NULL、显式指定的历史值，以及 TIMESTAMP 或 DATETIME 上的自动 DEFAULT / ON UPDATE CURRENT_TIMESTAMP。
今后插入数据时，DATETIME 默认值遵循应用会话的时钟。

请使用 1000–9999 年内有效的公历日期。MySQL 8 的 TIMESTAMP 范围为 UTC 1970-01-01 00:00:01 至 2038-01-19 03:14:07，
TIME 范围为 ±838:59:59。零日期、不完整日期、无效日历日期及不支持的默认值表达式都会中止导出，空表上的无效默认值也不例外。
MySQL 在备份前已规范化的值无法还原成原始输入。
流式加载和[断点恢复](#断点恢复原生-innodb-数据分块)均支持此类备份。
只识别旧版单行会话头的工具，在能够为每个 DDL 和数据会话应用 UTC 之前，必须拒绝这些表。

现有 MySQL 8 CI 作业通过 `tests/mysql8.sh` 运行 `tests/temporal.sh`。
它在 +09:00 和 -07:00 两台服务器之间，以串行和并行分区间两种模式比较 UTC 下的 SHOW CREATE、每一行数据、
Unix 时间戳、微秒以及默认值和自动更新行为。

### 启用多表并行导出

沿用上文的环境设置，使用新目录，按以下顺序追加**两个选项**。读取器数量必须为 2–16。

```sh
cargo run --locked --bin mydumper-rs -- parallel-backup --database shop --port 3306 --rows-per-file 10000 --threads 4 --allow-global-read-lock
```

如需在请求锁之前检查整个实例上的长时间运行语句，请追加 [`--long-query-guard 30`，还可选用 `--long-query-wait 10`](docs/query-guard.md)。
这需要直接授予全局 PROCESS 权限。默认保留正在运行的语句。仅当等待时间为正且用 `--kill-long-queries TICKET` 授权时，才可[取消一条专用且已登记的读取](docs/query-guard.md#cancel-one-registered-read)。启用前请评估连接复用的竞态风险。

仅当可以暂停**所有数据库**的写入时，才可在独立的 MySQL 8 实例上使用此模式。
账号还需要 RELOAD 或适用的 FLUSH_TABLES 权限，才能执行 [FLUSH TABLES WITH READ LOCK](https://dev.mysql.com/doc/refman/8.0/en/flush.html)。
长时间运行的语句可能延迟加锁，甚至在等锁时写入就可能开始排队。从启动前到退出，始终禁止 DDL 和权限变更。
如需记录 [binlog、GTID 和副本位点](docs/snapshot-position.md)，请追加 `--snapshot-position local` 或参阅该文档中限制更严格的副本模式。
锁覆盖行快照创建和所请求的位点读取，因此元数据和 AUTO_INCREMENT 仍受前述限制。切勿通过代理路由连接或将连接分散到多个副本。

1. 打开 N 个专用读取连接，设置 REPEATABLE READ。使用相同凭据再打开持锁连接和看门狗连接（峰值为 N+2 个连接）。
2. 获取全局读锁。在提交被阻塞期间，让每个读取器开启只读的 WITH CONSISTENT SNAPSHOT 事务。
   必须收到所有响应并在原持锁会话上成功执行 UNLOCK TABLES。在发现对象或输出文件之前关闭两个控制会话。
3. 以整表为单位分配给读取器，每个读取器一次流式读取一行。行和缓冲区所需内存随 N 增长。
   按表名的二进制顺序打印计数，所有读取器均完成并提交后才封存与串行模式相同的原生文件清单。
   长时间持有快照可能使 InnoDB 保留历史 undo 记录。

持锁会话的元数据锁等待超时为 3 秒，空闲超时为 6 秒。从请求加锁到解锁共用 5 秒时限。
发生失败或超时时，看门狗利用该账号终止自身连接的权限，请求终止持锁会话。
控制套接字超时为 5 秒，并行读取器的连接和 I/O 每次操作超时为 30 秒。
这些时限决定何时取消操作。若 MySQL 或主机停滞，无法保证服务端的清理耗时。重试前请检查服务端会话。
不会重连或回退。出错时工作线程停止领取新表，正在传输的数据流可能继续读完，未提交事务会在断开连接时回滚。
请丢弃所有未完成的输出目录。

### 多个读取器分段导出同一张表

在两个并行选项之后追加 `--split-primary-key`，即可按系统目录中的顺序处理表，并在**每张表内**使用读取器池。例如

```sh
cargo run --locked --bin mydumper-rs -- range-backup --database shop --port 3306 --rows-per-file 10000 --threads 4 --allow-global-read-lock --split-primary-key
```

全局暂停写入、超时、授权和 N+2 个峰值连接的要求不变。解锁后才由一个已有读取器查询单列主键的 MIN 和 MAX。
主键可以是有符号或无符号的 TINYINT、SMALLINT、MEDIUMINT、INT 或 BIGINT。
键值跨度最多分成 N 个相邻的闭区间。读取器使用各自原有的快照，按键值升序流式读取每个区间。
空表只生成 DDL。若表满足其他要求，但没有主键、使用复合主键或非整数主键，则改用一次普通全表扫描。

区间按键值空间划分，空洞或分布不均可能导致部分读取器空闲。小表很多时，该模式的开销可能更高。
每个区间独立创建有行数上限的文件。数字后缀从区间序号乘以 100000（现有 SQL 文件总数上限）开始，在区间内递增。
编号有意留空，按数字顺序回放即可保持主键顺序，不受完成先后影响。改变读取器数量可能改变文件边界。
任一区间失败都会中止导出，未完成目录仍按上述规则处理。

### 原生备份完整性检查

原生文件的后缀为 `.native.sql`、`.native.sql.gz` 或 `.native.sql.zst`。
例如，`shop.items.00000.native.sql.gz` 是第一个 gzip 分块。导出器以独占方式新建目录和文件。
失败的输出只保留用于排查，重试时使用新路径。`dump.partial` 一直保留到最后一步。
事务提交后，导出器回读文件并写入 `mydumper-rs.manifest`。清单默认使用版本 1 的文件头，
按计划顺序记录每个 SQL 文件实际存储字节（含压缩效果）的 SHA-256、长度及准确文件名，最后写入带文件数量的完成记录。
试运行和实际执行都会在启动任何客户端之前重建并比对清单。
缺少清单、出现意外条目、混用格式、输出不完整或比对不符都会被拒绝。

校验和可发现意外损坏，但无法鉴别被改写的文件和清单的真伪，
无法发现删除所有原生标记后改用传统文件名的情况，也无法防止并发修改。
直到恢复结束，目录都必须保持私有且不可变。传统 MyDumper 目录没有可验证的清单。

## 离线检查备份

请使用稳定版 Rust、Cargo 和编译 zstd 依赖所需的 C 工具链。离线生成计划和运行 Cargo 测试都不需要 MySQL。

```sh
cargo run --locked -- fixtures/shop
cargo run --locked -- fixtures/shop --dry-run
```

两条命令都会校验目录并打印相同的计划，不会启动客户端。示例将创建一张表，两个分块共提供三行数据。

```text
dry run (offline)
metadata present (completeness unverified)
4 SQL files
database shop-schema-create.sql
table    shop.items-schema.sql
data     shop.items.00000.sql
data     shop.items.00001.sql
```

## 支持的目录格式

请使用已写完、不可变且没有子目录的目录，其中最多可有 100,000 个可读、非空的常规 SQL 文件。按以下顺序处理各条目。

| 阶段 | 文件名 | 预期的可信内容 |
| --- | --- | --- |
| 1 | `DB-schema-create.sql` | 为 DB 执行 CREATE DATABASE |
| 2 | `DB.TABLE-schema.sql` | 为 TABLE 执行 CREATE TABLE |
| 3 | `DB.TABLE.CHUNK.sql` | 可独立执行的 INSERT 语句 |

所有 SQL 文件均可将 `.sql` 后缀替换为 `.sql.gz` 或 `.sql.zst`。允许混用压缩格式。
同一步骤即使压缩方式不同也视为重复。封存原生备份之前以及启动任何恢复客户端之前，都会离线流式读取每个 SQL 文件直到 EOF。
试运行执行相同的检查。解码输出为空、解码错误、帧内截断，或未压缩文件中出现 gzip 或 zstd 文件签名，都会导致预检失败。
恢复时重新打开并解码文件。这样会增加读取和 CPU 开销，但无需临时 SQL 副本。
每个解码器的 zstd 窗口上限为 128 MiB。解码后的总大小和解码时间均无限制。

只恢复可信且不可变的输入。这项检查无法验证 SQL 语义。传统归档即使丢失整帧，或在没有校验和的情况下发生损坏，仍可能成功解码。

同一阶段内，先按 ASCII 字节顺序排列库名和表名，再按数字顺序排列分块（2 在 10 之前）。
名称由 1–64 个 ASCII 字母、数字或下划线组成。禁止系统数据库名和仅大小写不同的冲突名称。
分块编号是十进制无符号 u64 值，允许前导零，因此同一张表的 01 和 1 会冲突。
表文件必须有对应的数据库文件，分块必须有对应的表文件。允许只含结构的备份。

对于传统备份，若存在可选的常规文件 `metadata`，会检查备份是否未完成、是否包含不支持的标志。
参阅[上游 MyDumper 测试和元数据限制](docs/upstream.md)。
工具**不会验证**是否缺少分块、编号是否有空缺、行数、SQL 语法、SQL 内的对象名及备份完整性，请自行核实。
未知条目会在执行前触发错误，包括未写完的元数据、符号链接、子目录、子分块、未分块的数据、LOAD DATA 附属文件及独立的视图、触发器或例程文件。
切勿通过重命名不支持的文件来绕过校验。

## 仅在全新且可丢弃的实例上执行

使用专用、空白、隔离且没有并发写入的 MySQL 8 服务器。切勿以现有部署为目标。
请先审查每个 SQL 文件。SQL 会以该账号的权限原样执行，可能切换到其他数据库或破坏数据。
请将账号权限限制在预定的新库内，使用可信的 PATH 和可信且未经改动的备份目录。

安装 Oracle 的 MySQL 8 `mysql` 客户端并配置专用的[登录路径](https://dev.mysql.com/doc/refman/8.0/en/option-file-options.html)。
编辑器会以交互方式提示输入并修改本地登录文件。启用执行模式前，请核实账号、路径和端口。
示例假定全新测试服务器使用端口 3307，账号名为 restore。

```sh
mysql_config_editor set --login-path=restore_demo --user=restore --password
cargo run --locked -- fixtures/shop --execute --port 3307 --login-path restore_demo
```

对于相互独立的表，可在执行命令末尾追加 `--threads 4`。默认值为 1，允许范围为 1–32。
加载任何数据之前，先串行创建数据库和表。每个工作线程按编号顺序发送一张表的所有分块，然后再领取下一张表。
不同表的进度行可能交错。如果顺序很重要，请使用单线程。每个活跃的数据流都需要独立的解码缓冲区和客户端连接。

请按示例顺序指定选项。登录路径名称遵循上文的标识符规则。
加载器不传递密码，会移除 MYSQL_PWD 并使用 `--no-defaults`（MySQL 仍会读取登录路径，包括默认组）。
本例强制使用 TCP 连接 127.0.0.1。所有使用该客户端的恢复操作都会禁用重连和本地文件导入（local infile）。

发送 SQL 前，只读查询必须报告可见的非系统库数量为零。这项保护无法发现隐藏的库、配置错误的登录路径或并发变更，因此务必保持隔离。
每个文件使用新的客户端进程，处理表结构和数据时选用文件名所指的数据库。
加载器通过标准输入流式发送字节，不经 shell，也不拆分 SQL。计划所需内存随文件数量增长。
客户端和服务端的语句大小限制仍然适用。为避免敏感 SQL 写入日志，客户端输出会被抑制。
失败时请检查报告的阶段和文件、退出状态、登录设置及服务器日志。

有工作线程报告失败后，各线程停止处理新文件，等待运行中的客户端结束。
先前的变更可能保留，包括失败文件中已执行的部分。请丢弃该实例，换一个全新实例重试。
普通表加载不支持回滚、断点恢复、依赖排序、延迟建索引、跨文件保留会话状态或 SQL 沙箱。

## 断点恢复原生 InnoDB 数据分块

请使用由 `mydumper-rs` 生成的单份**可信、不可变且完整**的原生 v1 或 v2 备份。
未压缩的 `.native.sql`、gzip `.native.sql.gz` 和 zstd `.native.sql.zst` 均使用下列命令。
保留原始文件名和存储字节，已完成的分块也不例外。即使解码后的 SQL 相同，重新压缩也会改变与清单的绑定关系。
恢复期间源端可以离线。切勿将新导出的文件拼入旧快照。导出中断后需要重新完整导出。
SHA-256 可检测变更，但无法证明来源。执行前请审查 SHOW CREATE 返回的语句。

从全新、独占、独立运行的 MySQL 8 目标实例开始。在备份目录之外的私有目录中存放新的恢复回执文件（receipt）。
直接授予目标账号 SHOW DATABASES 权限以便查看所有数据库（全局 SELECT 也可以），
并在备份对应的数据库和 `_myloader_rs_v1` 上授予 CREATE、SELECT 和 INSERT 权限。
为数据库授权时，须转义匹配模式中的下划线。
避免部分撤销权限、过滤元数据、启用复制或允许其他客户端修改数据、权限或 DDL。
协作锁仅协调这些可断点恢复的会话。即使在两次尝试之间，目标端也要保持隔离。
检查范围不包括隐藏触发器、并发变更和蓄意伪造状态。

```bash
set +x
read -r -p 'Target user: ' MYLOADER_USER
read -rs -p 'Target password: ' MYLOADER_PASSWORD
export MYLOADER_USER MYLOADER_PASSWORD
cargo run --locked -- backup-zst --execute --port 3307 --resumable ./restore.receipt
# 若数据加载中断（包括无法确定 COMMIT 结果的情况），请执行以下命令
cargo run --locked -- backup-zst --execute --port 3307 --resume ./restore.receipt
unset MYLOADER_USER MYLOADER_PASSWORD
```

* 连接前，两条命令都会对照清单验证全部文件，并将每个解码流读到 EOF。
  在准备阶段，加载器会在执行每条 DDL 前重新检查对应的数据流和存储字节的 SHA-256。
  此时失败可能留下先前已执行的 DDL。
* 两条命令都通过同一个 Rust 驱动连接持有命名锁，直到断开连接。首次启动要求实例为空。DDL 单独提交。
  只有所有库表结构都准备就绪后，加载器才会在进度账本的第 0 行记录随机任务标识和绑定信息，并将本地恢复回执同步到磁盘。
* 继续恢复时会核验恢复回执、服务器 UUID、清单的精确内容、数据库和 InnoDB 表清单、SHOW CREATE 定义（变化的 AUTO_INCREMENT 计数器除外）、
  可见触发器、按顺序排列的账本前缀及全部已提交行。
  追加数据或报告完成之前，加载器会重新读取 v1 账本中列出的可信分块，核对每个分块的行数并扫描每张目标表。
  JSON 列还须在服务端逐列检查类型。没有已提交分块的表必须为空。发现不符即停止，不改变进度。
  现有 v1 恢复回执仍可与对应的 v1 账本及原始备份配合使用。每次重试都会从这些文件重新计算内容并校验。
  状态缺失或不兼容时拒绝继续，不会迁移状态或退回到仅凭计数判断。
* 每行沿用导出器的列顺序和文本协议字节。NULL 有独立标记。
  非 NULL 字段包含长度和十六进制解码或移除日期时间引号后的确切字节。
  统一使用 UTC 可跨服务器时区比较 TIMESTAMP 时刻。DATE、DATETIME 和带符号的 TIME 保留原有的日历值或时长及小数秒精度。
* 对每张表，加载器都会新生成 32 字节的随机盐，比较行数以及加盐后各行 SHA-256 哈希之和对 2^256 取模的结果。
  行顺序不影响结果，重复行按出现次数参与计算。这种概率校验假定输入固定、服务器可信。
  校验在持有会话锁期间、下一次事务之前进行，会额外线性扫描一遍已提交的输入和目标行，即使对已完成的任务重试也一样。
  请为最大的目标行预留内存。启动时只检查此前已提交的行，本次调用结束时不会重扫本次新写入的行。
  如需验证已完成的恢复，请保持目标端隔离，再次执行相同的 `--resume` 命令。
* 每个分块的原生单行 INSERT 与对应的 `_myloader_rs_v1.chunks` 记录处于同一事务。
  账本保存序号、文件名、SHA-256 和行数。序号遵循实际计划顺序，区间文件编号不连续时也一样。
  加载器边读取边对存储字节计算哈希，每次解码一条 INSERT，在写入账本前检查 EOF、帧尾和摘要。
  尾部损坏、输入不符、SQL 错误（包括重复键）、警告或受影响行数异常都会中止该分块。之前提交的分块仍然持久保留。
* 不会创建明文中间文件。请按事务限制确定分块大小，并为计划、账本、解码器、一份表定义和最大语句预留内存。
  每个解码后的 DDL 文件或每行 INSERT 上限为 1 GiB。驱动和服务器的数据包上限可能更低。
  zstd 窗口上限仍为 128 MiB。此模式不支持批处理、多线程、登录路径、传统文件、任意数据 SQL、DDL 内部的分号或增量恢复。
* 请保留账本和恢复回执直到验证完成，即使恢复已成功。工具不会自动清理。
  恢复回执缺失或不完整、DDL 中断、输入改变或目标完整性存疑时，都需要排查。
  若无法确认已准备就绪，请丢弃测试目标，在全新实例上用新的恢复回执重新开始。
  切勿编辑进度，也不要在删除账本后复用目标实例。

### 断点恢复模式中的 UTC 日期时间文件

流式读取器可同时处理普通表和含 DATE、DATETIME、TIME、TIMESTAMP 的原生表。
日期时间文件的 SQL 模式行之后必须严格使用 `SET SESSION time_zone='+00:00';`，
相应的表结构文件还必须紧接着写入 `SET SESSION explicit_defaults_for_timestamp=1;`。
普通文件保留原有文件头。每次调用都会在持锁会话上设置这两个选项，然后再执行 DDL、计算指纹和插入数据。
只有 TIMESTAMP 时刻会进行时区转换。表示本地日历时间的 DATETIME、DATE 以及带符号的 TIME 时长应保留原始表示。

连接之前，读取器会检查文件头和原生行语法，并对照规范的 SHOW CREATE 检查日期时间列的顺序、类型及精度。
日期时间字面量必须使用有效的日期和时钟范围，小数秒位数须精确匹配（0–6 位），
UTC 下的 TIMESTAMP 须在 1970-01-01 00:00:01 至 2038-01-19 03:14:07 之间。
支持固定日期时间默认值以及与列定义匹配的 CURRENT_TIMESTAMP 默认值或自动更新。
不接受零日期、值中的时区偏移量或行中的表达式。这轮额外检查会读取所有分块，包括已提交的分块。
它无法预判重复键或服务器设置不兼容等 SQL 错误。此类错误仍按前述 DDL 和分块失败规则处理。

请以非 root 用户身份运行 `cargo build --locked`，再执行 `python3 tests/resume.py`。
PATH 中需有 MySQL 8 的 `mysqld` 和 `mysql`。测试会在 target 下创建临时服务器。
若 Linux 限制宿主机上的 MySQL 数据目录，请使用 `.github/workflows/resume.yml` 中的 Docker 命令。
CI 以非特权用户身份在同一环境运行服务器、中继和客户端，仅使用回环网络。
仅挂载两个二进制文件和测试脚本，均为只读。
测试会分别对未压缩、gzip 和 zstd 文件执行，覆盖截断后更新清单的数据流、重复键及预检后发生的变更（包括 SQL 不变但新增帧的情况）。
测试会精确检查账本前缀，并在重试前验证回滚。
针对日期时间表，测试会构造独立样本，在 +09:00 和 -07:00 两台服务器之间验证默认值、自动更新和小数秒。
CI 运行 `MYDUMPER_TEST_TEMPORAL_EXPORT=1 python3 tests/resume.py`，在日期时间恢复测试中执行实际并行导出。
错误文件头和字面量用例仍使用重新封存的样本。
中继通过拦截 MySQL 数据包，分别在执行 DDL、加载第二个分块、COMMIT 送达前以及客户端收到服务器的 OK 前制造中断。
对于含七行的 bag 表，三次数据阶段故障后预期已提交的分块数/行数依次为 1/2、1/2 和 2/4。
反复继续恢复后，两张非空表共应有六条账本记录。bag 表中有两个 NULL、三个十六进制的 61 和两个十六进制的 62，
另一张非空表的主键为 1 和 999999。
测试覆盖重复次数、重新排序、未记录的行、1 MiB 的 BLOB、0 至 6 位小数秒精度、服务器时区变更及完成前后相差一微秒的修改。
对于值变化、重复次数变化或主键相同而数据变化的情况，请查看含 `no writes` 的输出行。
这些断言会在可丢弃的实例上比对实际行、进度和 Performance Schema 写入计数器。恢复账号无需额外的监控权限。

## 本地检查

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

Unix 集成测试将 PATH 隔离到临时的模拟 mysql 可执行文件所在目录，测试排序、拒绝无效输入、预检、流式传输和失败处理。
GitHub Actions 的 MySQL 作业另行运行端到端测试。

在隔离的 Ubuntu 24.04 amd64 运行器上，按[工作流](.github/workflows/check.yml)安装 Docker、
Oracle MySQL 8 客户端（含 mysql_config_editor）、gzip、zstd、Python 3 和 MyDumper 1.0.19-1 后，运行以下命令。

```sh
cargo build --locked
bash tests/mysql8.sh
```

脚本在随机回环端口启动全新的 `mysql:8.0` 容器，仅为本测试使用无密码的 root 账号。
请使用可丢弃的运行器，确保没有其他用户或不可信的容器。
脚本会在串行、并行、gzip 和 zstd 各次运行间比较列定义、键、计数及全部六行数据，
再用 MyDumper 1.0.19-1（`--format=INSERT`）导出已验证的数据，并在另一台服务器上原样加载该目录。
样本覆盖两张简单的 InnoDB 表、UTF-8、NULL 和转义字符。还会检查试运行、拒绝非空目标以及重复键导致的失败。
其他上游版本、输出模式和有依赖关系的表不在本测试范围内。

原生备份测试保留已验证的上游服务器作为源端，另启动一个空白 MySQL 8 容器。
对于未压缩、gzip、zstd 和按主键分段的 zstd 导出，测试会比较四张表的 SHOW CREATE 和所有行，
覆盖空表、精确小数、无符号 BIGINT 及二进制值。还会验证备份缺失、被改动、遭截断或未完成时，目标库均未创建。
针对两种压缩算法，测试会将 samples 表的最后一个分块截断、损坏或替换为纯文本，然后重写清单中的哈希和长度。
即使如此，试运行和实际执行也都必须在 CREATE DATABASE 前拒绝每个问题目录。

对于未压缩、gzip 和 zstd 三种格式，并行测试用模拟写入程序在同一事务内更新三张表的版本。
测试通过 Performance Schema 观察两条同时运行的 SELECT，检查后续一次提交是否早于备份完成，
再在另一台空白服务器上验证版本一致性、每个键和二进制数据、多个分块及一张空表。
还会分次测试拒绝授予锁权限、阻塞加锁及终止流式读取器的情况，检查会话清理、写入进展以及是否拒绝不完整输出。

区间测试对同一张表的第 1–4096 行和第 4097–8192 行，检查并发连接的 ID 是否不同以及查询条件是否精确匹配。
在失败用例中会终止一个读取器。成功用例会在全新目标上验证分界点两侧及不同表的变更是否恢复到相同版本，
还会检查所有 ID 和二进制值、空表和单行表、有符号和无符号 BIGINT 的边界值、稀疏键以及回退到全表扫描的情况。

## 多库与按表筛选

用 `mydumper-rs backup --databases east,west --include-tables east.items,west.items --port 3306 --rows-per-file 10000 --backup-lock` 从同一个 InnoDB 行快照导出两张同名表。详见[筛选规则、权限和隔离恢复](docs/selection.md)。
