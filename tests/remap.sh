# Sourced after the delta round trip. The destination already has shop.
export MYLOADER_USER=root MYLOADER_PASSWORD=''
loader=target/debug/myloader-rs
sql "$dst" "CREATE DATABASE business; CREATE TABLE business.marker(i INT);
    INSERT INTO business.marker VALUES (42); CREATE DATABASE Taken;
    CREATE USER 'limited'@'%'; GRANT CREATE ON fresh.* TO 'limited'@'%';"
sql "$src" "USE shop;
    CREATE TABLE shop(id INT PRIMARY KEY,shop VARCHAR(80) DEFAULT 'shop' COMMENT 'shop.records',
        ts TIMESTAMP(6) NULL) COMMENT='shop and \`shop\`.records';
    INSERT INTO shop VALUES (1,'shop and \`shop\`.records','2024-03-01 12:34:56.123456'),(2,NULL,NULL);
    INSERT INTO records VALUES(100,'shop',X'0073686F70',99.99)"

snapshot() {
    sql "$1" "SET time_zone='+00:00'; USE \`$2\`; SHOW TABLES;
        SELECT default_character_set_name,default_collation_name FROM information_schema.schemata WHERE schema_name=DATABASE();
        SHOW CREATE TABLE records; SELECT id,HEX(label),HEX(payload),price FROM records ORDER BY id;
        SHOW CREATE TABLE bag; SELECT HEX(v),n FROM bag ORDER BY HEX(v),n;
        SHOW CREATE TABLE blank; SELECT * FROM blank;
        SHOW CREATE TABLE added; SELECT k FROM added ORDER BY k;
        SHOW CREATE TABLE shop; SELECT id,HEX(shop),ts FROM shop ORDER BY id"
}
snapshot "$src" shop > "$work/source-data"
load_new() {
    "$loader" "$work/$1" --execute --port "$dst" -B "$2" --threads 4
}
refuse() {
    if "$@"; then echo "unexpected success: $*"; exit 1; fi
}
for format in plain gzip zstd; do
    flags=()
    if [[ $format != plain ]]; then flags=(--compress "$format"); fi
    MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$work/$format" \
        --database shop --port "$src" --rows-per-file 1 ${flags[@]+"${flags[@]}"}
    load_new "$format" "copy_$format"
    refuse load_new "$format" "copy_$format"
    snapshot "$dst" "copy_$format" > "$work/copy"
    diff -u "$work/source-data" "$work/copy"
done

for target in shop SHOP mysql SYs INFORMATION_SCHEMA performance_schema _myloader_rs_v1 \
    'bad.name' 'bad`name' '' "$(printf '%065d' 0)" taken Taken business; do
    refuse load_new plain "$target"
done
MYLOADER_USER=limited refuse load_new plain taken
MYLOADER_USER=limited refuse load_new plain fresh
refuse "$loader" "$work/plain" --execute --port "$dst" --login-path delta
for option in --batch-native --resumable --resume; do
    refuse "$loader" "$work/plain" --execute --port "$dst" -B fresh "$option" receipt
done
refuse "$loader" fixtures/shop --execute --port "$dst" -B fresh
cp -R "$work/plain" "$work/broken"
printf x >> "$work/broken/shop-schema-create.native.sql"
refuse load_new broken fresh
rm "$work/broken/mydumper-rs.manifest"
refuse load_new broken fresh

# Recompute the inventory to exercise the SQL checks independently of SHA.
python3 - "$work" <<'PY'
import hashlib, pathlib, shutil, sys
root = pathlib.Path(sys.argv[1])
for case in ['qualified', 'foreign', 'multiple', 'wrong_column', 'partial']:
    d = root / case
    shutil.copytree(root / 'plain', d)
    m = d / 'mydumper-rs.manifest'
    lines = m.read_text().splitlines()
    names = [line.split()[2] for line in lines[1:-1]]
    if case == 'multiple':
        names.insert(0, 'other-schema-create.native.sql')
        (d / names[0]).write_bytes((d / names[1]).read_bytes().replace(b'shop', b'other'))
    else:
        name, before, after = {
            'qualified': ('shop.records.00000', 'INTO `records`', 'INTO `shop`.`records`'),
            'foreign': ('shop.records-schema', 'TABLE `records`', 'TABLE `business`.`records`'),
            'wrong_column': ('shop.records.00000', '`label`', '`other`'),
            'partial': ('shop.records.00000', 'VALUES (', 'VALUES (9999999999999999999999'),
        }[case]
        path = d / (name + '.native.sql')
        original = path.read_text()
        assert before in original
        path.write_text(original.replace(before, after))
    with m.open('w') as f:
        print(lines[0], file=f)
        for name in names:
            data = (d / name).read_bytes()
            print(hashlib.sha256(data).hexdigest(), len(data), name, file=f)
        print('complete', len(names), file=f)
PY
for case in qualified foreign multiple wrong_column; do
    "$loader" "$work/$case" --dry-run
    refuse load_new "$case" fresh
done
[[ $(sql "$dst" "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='fresh'") == 0 ]]
refuse load_new partial unfinished
sql "$dst" 'SHOW CREATE TABLE unfinished.records'
refuse load_new plain unfinished
[[ $(sql "$dst" 'SELECT COUNT(*) FROM unfinished.records') == 0 ]]

load_new plain winner >"$work/one" 2>&1 &
one=$!
"$loader" "$work/plain" --execute --port "$dst" --target-database winner >"$work/two" 2>&1 &
two=$!
wins=0
if wait "$one"; then wins=$((wins+1)); fi
if wait "$two"; then wins=$((wins+1)); fi
cat "$work/one" "$work/two"
[[ $wins == 1 ]]
snapshot "$dst" winner > "$work/winner"
diff -u "$work/source-data" "$work/winner"
compare "$dst" > "$work/after"
diff -u "$work/expected" "$work/after"
[[ $(sql "$dst" 'SELECT * FROM business.marker') == 42 ]]
[[ -z $(sql "$dst" 'SHOW TABLES FROM Taken') ]]
echo 'Remap verified for plain, gzip, zstd, competing loaders, partial failure and untouched sentinels'
MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$work/recheck" \
    --database winner --port "$dst" --rows-per-file 2
"$loader" "$work/recheck" --dry-run
"$loader" "$work/recheck" --execute --port "$dst" --target-database verified
snapshot "$dst" verified > "$work/verified"
diff -u "$work/source-data" "$work/verified"
