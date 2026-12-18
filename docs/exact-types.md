# FLOAT、DOUBLE、ENUM 和 SET 的原生往返

以 MySQL 实际保存的值为准。写入源库前后的舍入、截断、非法成员替换等历史信息无法恢复。原生文件名、v1 清单和续传账本格式不变。旧备份继续沿用原有字面量。读取新增类型请同时升级导出和恢复工具。原有的 `-B` 受限 DDL 语法未扩展。

| 列 | 原生 INSERT 和续传比较 | 支持边界 |
| --- | --- | --- |
| FLOAT | 预处理语句读取二进制 f32，精确提升为 f64，写成科学计数法。例如 1 的下一个值为 `1.0000001192092896e0` | 避免文本协议显示舍入，也避免把最大值写成超出 FLOAT 范围的短小数 |
| DOUBLE | 二进制 f64 的可往返科学计数法，包括 `5e-324` 和 `1.7976931348623157e308` | 两种浮点均支持有限值和正零。读到负零或非有限值时拒绝。拒绝保留显式小数位的 `FLOAT(M,D)`、`DOUBLE(M,D)` |
| ENUM | 无引号的十进制序号，从 1 到声明成员数 | `ENUM('2','1','')` 的数字标签 '1' 写成 2，合法空成员写成 3。非严格模式留下的错误序号 0 会中止导出 |
| SET | 无引号的无符号十进制位图，按声明顺序从最低位开始 | 1 至 64 个成员。空集合为 0，选择空字符串成员仍设置对应位。允许第 64 位和全位图 18446744073709551615 |

四列均单独编码 SQL NULL。含这些列的表通过预处理语句流式读取，其余列转换为二进制字符串以保留既有字节格式。普通恢复执行可信 SQL，批量和续传另按声明检查规范字面量、序号和位图范围。续传用相同投影重读已提交行，比较加盐行指纹。不会用格式化浮点文本、标签排序规则或 SET 显示字符串判断相等。

## 定义和默认值

沿用 SHOW CREATE 的列顺序、标签、字符集、排序规则和可空性。支持 utf8mb4、utf8mb3、gbk 和 latin1。MySQL 可能在 SHOW CREATE 和 COLUMN_TYPE 中把四字节字符替换成问号。含问号的成员定义一律拒绝，包括原本就有问号或未使用的成员。沿用已有的字符集可逆性检查及续传对 DDL 分号等限制。只支持严格模式可重建的定义。

SHOW CREATE 可能把 FLOAT 默认值显示为 1，或把选中空成员的 SET 默认值显示为空集合。导出在同一快照通过二进制协议读取 DEFAULT(列)，即使空表也能取值。浮点常量改写为精确科学计数法，包含空成员位的 SET 常量用数值位图。普通 ENUM 和 SET 字符串默认值保持原样。四类列均拒绝表达式默认值、生成列和不可见列。导出检查失败会留下 dump.partial，不发布完整清单。

## 复现

在非 root 账户准备 MySQL 8 的 mysqld、mysql、mysql_config_editor 和 Python 3，分别将 8.0 或 8.4 工具目录放在 PATH 最前面运行。

```sh
cargo build --locked
python3 -m venv target/probe
target/probe/bin/pip install mysql-connector-python==9.4.0
target/probe/bin/python -Bu tests/exact_types.py
python3 -Bu tests/native_types.py
MYDUMPER_TEST_TEMPORAL_EXPORT=1 python3 -Bu tests/resume.py
```

Linux CI 用 `tests/exact_types.py --docker 8.0` 和 `--docker 8.4` 分别启动一对临时实例。每组使用随机回环端口和临时密码。plain 串行、gzip 和 zstd 双线程整型主键切分，分别运行普通、批量、断连续传和完成后再次续传。脚本输出两张源表逐行的 IEEE 754 十六进制位、序号和位图，通过独立 Python 预处理游标逐项核对每次恢复结果。另比对 SHOW CREATE、字符集和实际字节，并在回滚事务中省略列以检查默认行为。每次中断后分别修改 FLOAT 和 DOUBLE 末位、ENUM 序号、SET 空成员位和最高位，检查拒绝后账本和写计数不变。测试覆盖同版本双实例，未承诺跨版本或跨数据库产品的解析一致性。
