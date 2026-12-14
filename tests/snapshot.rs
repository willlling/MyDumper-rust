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

#[test]
fn help_describes_both_single_reader_modes() {
    for flag in ["--help", "-h"] {
        let out = Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
            .env_clear()
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty());
        for mode in ["--no-locks", "--backup-lock"] {
            let mixed = Command::new(env!("CARGO_BIN_EXE_mydumper-rs"))
                .env_clear()
                .args([flag, mode])
                .output()
                .unwrap();
            assert!(!mixed.status.success() && mixed.stdout.is_empty());
        }
        let help = String::from_utf8(out.stdout).unwrap();
        for expected in [
            "Usage: mydumper-rs",
            "--rows-per-file",
            "--compress",
            "--threads",
            "--allow-global-read-lock",
            "--split-primary-key",
            "--no-locks | --backup-lock",
            "BACKUP_ADMIN",
            "concurrent DML",
        ] {
            assert!(help.contains(expected), "{help}");
        }
    }
}
