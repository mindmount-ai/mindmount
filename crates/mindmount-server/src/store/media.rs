use mindmount_proto::path::FsPath;

/// The media type the file name's extension suggests, for writes that declare none.
pub fn guess_media_type(path: &FsPath) -> Option<String> {
    mime_guess::from_path(path.name())
        .first()
        .map(|mime| mime.essence_str().to_owned())
}
