use std::process::Command;
/// A deliberately small local-only profile. Remote credential profiles are separate capabilities.
pub(crate) fn configure_environment(command: &mut Command) {
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("XDG_CONFIG_HOME", "/nonexistent")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0");
}
pub fn configure(command: &mut Command) {
    configure_environment(command);
    for config in [
        "core.hooksPath=/dev/null",
        "core.attributesFile=/dev/null",
        "core.fsmonitor=false",
        "gc.auto=0",
        "pack.threads=2",
        "pack.windowMemory=16m",
        "pack.deltaCacheSize=16m",
        "advice.graftFileDeprecated=false",
        "maintenance.auto=false",
        "core.fsync=objects,reference",
        "core.fsyncMethod=fsync",
        "protocol.ext.allow=never",
        "filter.lfs.process=",
        "filter.lfs.clean=",
        "filter.lfs.smudge=",
        "filter.lfs.required=false",
        "merge.lfs.driver=",
        "merge.lfs.recursive=binary",
        "credential.helper=",
        "core.askPass=",
        "core.pager=cat",
    ] {
        command.arg("-c").arg(config);
    }
}
