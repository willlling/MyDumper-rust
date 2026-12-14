use std::process::Command;

#[test]
fn incompatible_modes_fail_before_writing() {
    let dir = std::env::temp_dir().join(format!("snapshot-invalid-{}", std::process::id()));
    for mode in ["--no-locks", "--backup-lock"] {
        for other in [
            "--no-locks",
            "--backup-lock",
            "--threads 2 --allow-global-read-lock",
            "--threads 2 --allow-global-read-lock --split-primary-key",
            "--snapshot-position local",
            "--long-query-guard 5",
            "--threads 2 --allow-global-read-lock --snapshot-position replica",
            "--threads 2 --allow-global-read-lock --long-query-guard 5",
        ] {
            for flags in [format!("{mode} {other}"), format!("{other} {mode}")] {
                let output = Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
                    .env_clear()
                    .arg(&dir)
                    .args([
                        "--database",
                        "shop",
                        "--port",
                        "3307",
                        "--rows-per-file",
                        "2",
                    ])
                    .args(flags.split_whitespace())
                    .output()
                    .unwrap();
                assert!(!output.status.success() && !dir.exists(), "{flags}");
            }
        }
    }
}
