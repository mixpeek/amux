use super::*;
use crate::api::ledger::{append, Event};
use std::io::Read;

/// The package is checked by its own verify.py, the way an auditor would, and
/// the same script refuses it once one row is changed.
#[test]
fn a_package_checks_out_on_its_own_and_a_changed_one_does_not() {
    let c = crate::db::migrate::test_memdb();
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    for i in 0..3 {
        append(&c, &Event { event_id: format!("e{i}"), ts_ms: now - 1000 + i, kind: "interaction".into(), actor: "worker:a".into(), authority: Some("worker_token".into()),
            action: Some("POST /api/board".into()), resource: Some("board:board".into()), decision: Some("allowed".into()), ..Default::default() });
    }
    let (bytes, n) = build(&c, home.path(), None, 1.0, "").unwrap();
    assert_eq!(n, 3);
    let out = tempfile::tempdir().unwrap();
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let p = out.path().join(f.name().unwrap().as_ref());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut b = vec![];
        f.read_to_end(&mut b).unwrap();
        std::fs::write(p, b).unwrap();
    }
    let dir = out.path().join("amux-audit");
    let check = || {
        let o = std::process::Command::new("python3").arg("-I").arg(dir.join("verify.py")).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let (ok, said) = check();
    assert!(ok && said.contains("3 match their hash"), "{said}");
    let f = dir.join("records.json");
    std::fs::write(&f, std::fs::read_to_string(&f).unwrap().replacen("worker:a", "worker:b", 1)).unwrap();
    let (ok, said) = check();
    assert!(!ok && said.contains("does not match the hash it was sealed with") && said.contains("records.json was changed"), "{said}");
}
