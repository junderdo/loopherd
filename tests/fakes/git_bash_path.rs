/// `path` with Git's `usr_bin` ahead of any other dir holding a `bash.exe`,
/// such as System32's, which is WSL's: a script's `bash` or `env bash` then
/// finds Git Bash, while a fake earlier on `path` still shadows Git's tools.
fn git_bash_path(path: &std::ffi::OsStr, usr_bin: &std::path::Path) -> std::ffi::OsString {
    let mut dirs: Vec<std::path::PathBuf> = std::env::split_paths(path).collect();
    let at = dirs
        .iter()
        .position(|dir| dir == usr_bin || dir.join("bash.exe").is_file())
        .unwrap_or(dirs.len());
    if dirs.get(at).is_none_or(|dir| dir != usr_bin) {
        dirs.insert(at, usr_bin.to_path_buf());
    }
    std::env::join_paths(dirs).unwrap()
}
