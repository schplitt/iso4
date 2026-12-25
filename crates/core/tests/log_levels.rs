//! Each `ISO4_LOG` level, set through [`iso4_core::log`], prints its own
//! records and the more severe ones, on a real process's stderr.

const CHILD: &str = "ISO4_LOG_LEVELS_CHILD";

#[test]
fn each_level_prints_itself_and_the_more_severe_ones() {
    if let Ok(level) = std::env::var(CHILD) {
        let (level, complaint) = iso4_core::log::level_from_env(Some(&level), None);
        assert_eq!(complaint, None);
        iso4_core::log::init(level);
        log::error!("at error");
        log::warn!("at warn");
        log::info!("at info");
        log::debug!("at debug");
        log::trace!("at trace");
        return;
    }
    let levels = ["error", "warn", "info", "debug", "trace"];
    for (i, level) in levels.iter().enumerate() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "each_level_prints_itself_and_the_more_severe_ones",
            ])
            .arg("--nocapture")
            .env(CHILD, level)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let want: String = levels
            .iter()
            .take(i + 1)
            .map(|l| format!("[iso4-v8] at {l}\n"))
            .collect();
        assert_eq!(String::from_utf8(out.stderr).unwrap(), want, "{level}");
    }
}
