use super::{
    native::{path_is_forbidden, stage_in, validate_attachment_with_data_root},
    validate_attachment,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[test]
fn staging_keeps_the_selected_file_when_the_album_is_replaced() {
    let scratch = tempfile::Builder::new()
        .prefix("messages-test-")
        .tempdir()
        .unwrap();
    let album = scratch.path().join("Album");
    fs::create_dir(&album).unwrap();
    let photo = album.join("Photo.png");
    let original = b"\x89PNGselected";
    fs::write(&photo, original).unwrap();
    let mut selected = validate_attachment(&photo).unwrap();
    fs::rename(&album, scratch.path().join("Archive")).unwrap();
    fs::create_dir(&album).unwrap();
    fs::write(&photo, b"\x89PNGreplacement").unwrap();
    let staged = stage_in(&mut selected, &scratch.path().join("Staging"), None).unwrap();
    assert_eq!(fs::read(&staged).unwrap(), original);
    assert_eq!(selected.receipt.size_bytes, original.len() as u64);
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(staged.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn private_and_non_regular_files_are_not_attachments() {
    let home = dirs::home_dir().unwrap();
    let data = Path::new("/System/Volumes/Data");
    for private in [
        Path::new("/etc").to_owned(),
        "/private/etc".into(),
        home.join("Proxy"),
    ] {
        let photo = private.join("Photo.png");
        assert!(path_is_forbidden(&photo, None));
        assert!(path_is_forbidden(
            &data.join(photo.strip_prefix("/").unwrap()),
            None
        ));
    }
    let scratch = tempfile::Builder::new()
        .prefix("messages-test-")
        .tempdir()
        .unwrap();
    for folder in [
        ".private",
        ".ssh",
        "Library/Application Support",
        "Library/Messages",
        "Keychains",
    ] {
        let directory = scratch.path().join(folder);
        fs::create_dir_all(&directory).unwrap();
        let photo = directory.join("Photo.png");
        fs::write(&photo, b"\x89PNGdata").unwrap();
        assert!(validate_attachment(&photo).is_err());
        let alias = scratch.path().join("Imported");
        std::os::unix::fs::symlink(&directory, &alias).unwrap();
        assert!(validate_attachment(&alias.join("Photo.png")).is_err());
        fs::remove_file(alias).unwrap();
    }
    let photo = scratch.path().join("Photo.png");
    fs::write(&photo, b"\x89PNGdata").unwrap();
    let link = scratch.path().join("Shared.png");
    fs::hard_link(&photo, &link).unwrap();
    assert!(validate_attachment(&link).is_err());
    fs::remove_file(link).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&photo)
        .unwrap()
        .set_len(20_000_001)
        .unwrap();
    assert!(validate_attachment(&photo).is_err());

    let data_root = scratch.path().join("DataRoot");
    fs::create_dir(&data_root).unwrap();
    let secret_photo = data_root.join("Secret.png");
    fs::write(&secret_photo, b"\x89PNGsecret").unwrap();
    let alias = scratch.path().join("Exported");
    std::os::unix::fs::symlink(&data_root, &alias).unwrap();
    for path in [secret_photo, alias.join("Secret.png")] {
        assert!(validate_attachment_with_data_root(&path, None).is_ok());
        assert!(validate_attachment_with_data_root(&path, Some(&data_root)).is_err());
    }
}

#[test]
fn a_named_pipe_is_rejected_without_waiting_for_a_writer() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt, sync::mpsc, time::Duration};
    let scratch = tempfile::Builder::new()
        .prefix("messages-test-")
        .tempdir()
        .unwrap();
    let pipe = scratch.path().join("Capture.png");
    let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(validate_attachment(&pipe).is_err()).unwrap());
    assert!(receiver.recv_timeout(Duration::from_millis(200)).unwrap());
}
