use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use log::debug;

use crate::{PKG, VSN, dirs::tmp, green::Green, sys::fs};

/// Sentinels (and the Containerfiles next to them) go once unused for that long: each builder,
/// version and lockfile makes more of them. One that went only gets its build done again.
const SENTINELS_FOR: Duration = Duration::from_hours(24);

impl Green {
    /// Includes builder container ID so its recreation retries builds
    pub(crate) fn sentinel_path(&self, name: &str, ext: &str) -> Utf8PathBuf {
        let builder =
            self.computed.builder_id.as_deref().map(|id| format!("x{id:.12}")).unwrap_or_default();
        tmp().join(format!("{PKG}v{VSN}{builder}-{name}.{ext}"))
    }

    /// Removes our sentinels last used long ago (see [`SENTINELS_FOR`]): of other builders and
    /// versions too. Others' are theirs to remove: `$TMPDIR` may be everyone's.
    pub(crate) fn gc_sentinels(&self) {
        let Some(ref dirs) = self.computed.paths.dirs else { return };
        let Ok(us) = fs().uid(&dirs.var_run) else { return };
        gc_sentinels(&tmp(), us, SystemTime::now());
    }
}

/// See [`Green::gc_sentinels`]
fn gc_sentinels(tmpdir: &Utf8Path, us: u32, now: SystemTime) {
    let Ok(paths) = fs().read_dir(tmpdir) else { return };
    let prefix = format!("{PKG}v");
    for path in paths {
        let ours = path.file_name().is_some_and(|name| name.starts_with(&prefix))
            && !fs().is_dir(&path)
            && fs().uid(&path).is_ok_and(|owner| owner == us);
        let old = || {
            fs().stamp(&path).is_ok_and(|stamp| {
                now.duration_since(stamp.modified).is_ok_and(|age| age > SENTINELS_FOR)
            })
        };
        if ours && old() {
            debug!("removing sentinel last used over {SENTINELS_FOR:?} ago: {path}");
            let _ = fs().remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::{SENTINELS_FOR, gc_sentinels};
    use crate::sys::{Sys, fake::FakeFs, fs};

    #[test]
    fn sentinels_go_a_day_after_their_last_use() {
        let fake = FakeFs::new();
        let _guard = Sys::install(Sys { fs: fake.clone(), ..Sys::fake() });
        let old = SENTINELS_FOR + Duration::from_secs(1);
        let aged = [
            ("/tmp/cargo-greenv0.1.0xabc-prebuild-1.done", old, false),
            ("/tmp/cargo-greenv0.1.0xabc-prebuild-1.Dockerfile", old, false),
            ("/tmp/cargo-greenv0.2.0xdef-prebuild-2.done", Duration::from_hours(1), true),
            ("/tmp/cargo-greenv0.1.0-someone-elses.done", old, true),
            ("/tmp/other-tool.done", old, true),
        ];
        for (path, age, _) in aged {
            fake.file(path, "");
            fake.age(path, age);
        }
        fake.chown("/tmp/cargo-greenv0.1.0-someone-elses.done", 1001);

        gc_sentinels("/tmp".into(), 1000, SystemTime::now());

        for (path, _, kept) in aged {
            assert_eq!(fs().exists(path.into()), kept, "{path}");
        }
    }
}
