# 原生 InnoDB 生成列和不可见列

普通恢复、批量恢复和事务续传沿用原有命令。请使用相同版本的 MySQL 8、可信的原生备份和独占的空目标。不可见列要求 MySQL 8.0.23 或更新版本。改库名恢复的 DDL 白名单没有扩展。

```sql
CREATE TABLE totals (
  id INT PRIMARY KEY,
  quantity INT INVISIBLE DEFAULT 1,
  price DECIMAL(9,2),
  amount DECIMAL(15,2) AS (quantity * price) STORED,
  doubled DECIMAL(16,2) AS (amount * 2) VIRTUAL INVISIBLE,
  KEY (doubled)
) ENGINE=InnoDB;
```

这里导出和恢复的列依次是 `id`、`quantity`、`price`。导出显式读取普通不可见列，保留 NULL 和与默认值不同的值。MySQL 依据 DDL 计算其余两列并维护索引。导出将 SHOW CREATE 的版本注释 `/*!80023 INVISIBLE */` 写为显式关键字，防止旧服务器静默忽略可见性。标记数和元数据不一致时拒绝导出。批量与续传在写入前核对这类表的完整可写列顺序。续传也按该顺序读取目标，逐表校验原始值和重复次数。

## 保真边界

- 至少需要一个可写列。生成结果限整数或 DECIMAL。表达式按 SHOW CREATE 的规范形式识别，允许有符号整数或有符号 DECIMAL 列、非负有符号 64 位整数字面量以及二元加、减、乘，嵌套最深 64 层。依赖可以是其他受支持的生成列或不可见列。时间、字符、无符号列依赖、函数和除法等会被拒绝，避免时区、字符填充、无符号减法或除法精度设置影响重算。
- 每行在导出快照内以 NULL 安全的等值比较核对生成列和表达式。旧的宽松 SQL 模式可能曾将结果截断，例如把 201 写入 TINYINT。发现不符就中止，舍入造成的差异也会被拒绝。失败目录含 `dump.partial`，不能用于恢复。
- 普通不可见列遵循各类型既有校验。支持固定默认值及原有时间类型的 CURRENT_TIMESTAMP 和 ON UPDATE 子集，拒绝其他不可见列默认表达式。时间列按 UTC 传送。恢复后新写入仍使用应用会话的时间和 SQL 模式。
- 导出会开启当前会话的 GIPK 元数据可见性。对于不可见的自增 `my_row_id`，再关闭显示进行核对。MySQL 视为自动生成隐藏主键的列会被拒绝，包括服务器无法区分的同形手建键。目标需关闭 `sql_generate_invisible_primary_key`，避免给无主键表增列。

## 复现

将同一版 MySQL 8.0.30+ 或 8.4 的 mysqld、mysql、mysql_config_editor 放在 PATH 中，使用非 root 用户运行。脚本使用临时目录和两个独立的本机实例，源为 UTC+8，目标为 UTC−7。

```sh
cargo build --locked
python3 -Bu tests/derived.py
```

脚本比较 DDL、索引、显式列值、星号查询和恢复后的插入更新，覆盖普通、gzip、zstd、并行主键切分、批量、提交中断、重复行和异常输入。
