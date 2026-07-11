pub(crate) fn cli_version() -> String {
    codex_build_info::BuildInfo::get()
        .release_version()
        .to_string()
}
