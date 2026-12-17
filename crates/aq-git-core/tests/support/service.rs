//! Open services with the same real Git used by repository setup.
pub fn open(
    path: impl AsRef<std::path::Path>,
) -> aq_git_core::Result<aq_git_core::RepositoryService> {
    let mut service = aq_git_core::RepositoryService::from_state_root_with_git(
        aq_git_core::state::StateRoot::open(path)?,
        crate::test_git::executable().into(),
    )?;
    if let Some(path) = std::env::var_os("AQ_GIT_TEST_GIT_LFS") {
        service.repositories.runner = service
            .repositories
            .runner
            .clone()
            .with_lfs_executable(path.into())?;
    }
    Ok(service)
}
