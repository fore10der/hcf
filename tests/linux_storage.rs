#![cfg(target_os = "linux")]

use std::process::Command;

fn run_factory(envs: &[(&str, Option<&str>)], args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(args);
    cmd.env_remove("FACTORY_HOME");
    cmd.env_remove("XDG_DATA_HOME");
    cmd.env_remove("XDG_CONFIG_HOME");
    for &(key, value) in envs {
        match value {
            Some(value) => {
                cmd.env(key, value);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    cmd.output().unwrap()
}

#[test]
fn linux_storage_uses_factory_home_then_xdg_then_home_default() {
    let tmp = tempfile::tempdir().unwrap();

    // Default: ~/.local/share/factory
    let home1 = tmp.path().join("home-default");
    std::fs::create_dir_all(&home1).unwrap();
    let out = run_factory(&[("HOME", Some(home1.to_str().unwrap()))], &["projects"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let default_root = home1.join(".local/share/factory");
    assert!(default_root.join("factory.db").exists());
    assert!(default_root.join("worktrees").is_dir());
    assert!(default_root.join("logs/tasks").is_dir());

    // XDG_DATA_HOME changes the default root.
    let home2 = tmp.path().join("home-xdg");
    std::fs::create_dir_all(&home2).unwrap();
    let xdg = tmp.path().join("xdg-data");
    let out = run_factory(
        &[
            ("HOME", Some(home2.to_str().unwrap())),
            ("XDG_DATA_HOME", Some(xdg.to_str().unwrap())),
        ],
        &["projects"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(xdg.join("factory/factory.db").exists());
    assert!(!home2.join(".local/share/factory").exists());

    // Empty FACTORY_HOME falls through to XDG.
    let out = run_factory(
        &[
            ("HOME", Some(home2.to_str().unwrap())),
            ("XDG_DATA_HOME", Some(xdg.to_str().unwrap())),
            ("FACTORY_HOME", Some("")),
        ],
        &["projects"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Nonempty FACTORY_HOME overrides XDG_DATA_HOME.
    let home3 = tmp.path().join("home-factory");
    let xdg2 = tmp.path().join("xdg-unused");
    let factory_home = tmp.path().join("custom-factory");
    std::fs::create_dir_all(&home3).unwrap();
    let out = run_factory(
        &[
            ("HOME", Some(home3.to_str().unwrap())),
            ("XDG_DATA_HOME", Some(xdg2.to_str().unwrap())),
            ("FACTORY_HOME", Some(factory_home.to_str().unwrap())),
        ],
        &["projects"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(factory_home.join("factory.db").exists());
    assert!(!xdg2.exists());
    assert!(!home3.join(".local/share/factory").exists());
}

#[test]
fn linux_storage_root_is_created_idempotently() {
    let tmp = tempfile::tempdir().unwrap();
    let factory_home = tmp.path().join("factory-home");
    let factory_home_s = factory_home.to_string_lossy().to_string();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home_s = home.to_string_lossy().to_string();
    for _ in 0..2 {
        let out = run_factory(
            &[
                ("HOME", Some(home_s.as_str())),
                ("FACTORY_HOME", Some(factory_home_s.as_str())),
            ],
            &["projects"],
        );
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(std::path::Path::new(&factory_home_s).join("factory.db").exists());
}
