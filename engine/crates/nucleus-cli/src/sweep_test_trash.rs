//! Barge's area-scoped trash sweep, run under the engine's subprocess deadline.

use std::{
    io,
    path::{Path, PathBuf},
};

use barge::{Absent, Area, Barge, Location};

#[derive(clap::Args)]
pub(super) struct Args {
    area: String,
    volume: String,
    original: PathBuf,
}

pub(super) fn run(args: &Args) -> super::Result<()> {
    if !args.area.starts_with("scratch-") || !args.area.ends_with("/nucleus") {
        return Err(io::Error::other("expected a Nucleus scratch area").into());
    }
    let area = Barge::open()?.find_area(&args.area)?;
    if sweep(&area, &args.volume, &args.original)? {
        Ok(())
    } else {
        Err(io::Error::other("Barge test trash remains unconfirmed").into())
    }
}

fn sweep(area: &Area, volume: &str, original: &Path) -> barge::Result<bool> {
    let ready = || {
        Ok::<_, barge::Error>(
            matches!(area.location()?, Location::Volume(path) if original.parent() == Some(path.as_path()))
                && matches!(original.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound),
        )
    };
    // Search only the verified volume-backed area. An unavailable volume can
    // also give an empty sweep report, so check that it is still present.
    Ok(area.volume().name() == volume
        && matches!(area.record().absent, Absent::Fail)
        && ready()?
        && area.sweep_trash()?.kept.is_empty()
        && ready()?)
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use barge::{AreaSpec, FakeOs, ManualClock, VolumeRegistration};
    use rustix::fs::{FlockOperation, flock};

    use super::*;

    #[test]
    fn retries_an_interrupted_barge_rename_and_preserves_live_roots() {
        let fixture = tempfile::tempdir().unwrap();
        let mount = fixture.path().canonicalize().unwrap().join("disk");
        fs::create_dir(&mount).unwrap();
        let os = FakeOs::with_volume(&mount, "a74e237f-a070-417c-b83e-ab5f4cfaf15d", 1024);
        let barge = Barge::open_with(
            fixture.path().join("state"),
            Arc::new(os),
            Arc::new(ManualClock::new(1)),
        )
        .unwrap();
        barge
            .register_volume(VolumeRegistration::new("Scratch", &mount).floor_bytes(0))
            .unwrap();
        let area = barge
            .area(AreaSpec::new(
                "scratch-a74e237fa070417cb83eab5f4cfaf15d",
                "nucleus",
                "Scratch",
            ))
            .unwrap();
        let live = area.create_root("live").unwrap();
        let root = area.create_root("released").unwrap();
        let trash = root.path.parent().unwrap().join(".trash");
        fs::create_dir(&trash).unwrap();
        // Barge can leave either the original trash name or a claimed,
        // collision-suffixed name after an interrupted sweep.
        let kept = trash.join(format!(".barge-claim-{}.1", root.folder));
        fs::rename(&root.path, &kept).unwrap();
        let payload = kept.join("payload");
        fs::write(&payload, "still in Barge custody").unwrap();
        let busy = fs::File::open(&kept).unwrap();
        flock(&busy, FlockOperation::LockExclusive).unwrap();

        assert!(!sweep(&area, "Scratch", &root.path).unwrap());
        assert!(payload.is_file());
        drop(busy);
        assert!(!sweep(&area, "other", &root.path).unwrap());
        assert!(payload.is_file());
        assert!(sweep(&area, "Scratch", &root.path).unwrap());
        assert!(!kept.exists());
        assert!(live.path.is_dir());
    }
}
