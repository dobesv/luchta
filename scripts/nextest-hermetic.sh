#!/bin/sh

# Nextest deliberately inherits its own environment into every test process.
# Strip that environment at the process boundary so developer- or CI-specific
# Luchta settings cannot silently change test behavior.
set -eu

# This canary proves that this wrapper both ran and removed a non-allowlisted
# variable. The luchta-test-support test checks the result inside nextest.
LUCHTA_HERMETIC_TEST_CANARY=present
export LUCHTA_HERMETIC_TEST_CANARY

HERMETIC_SAVED_IFS=$IFS
IFS='
'
for HERMETIC_ENV_ENTRY in $(env); do
    HERMETIC_ENV_NAME=${HERMETIC_ENV_ENTRY%%=*}

    # Only pass names that can safely be given to the shell's unset builtin.
    case "$HERMETIC_ENV_NAME" in
        [A-Za-z_]*)
            case "$HERMETIC_ENV_NAME" in
                *[!A-Za-z0-9_]*) continue ;;
            esac
            ;;
        *) continue ;;
    esac

    case "$HERMETIC_ENV_NAME" in
        # Executable lookup, user-directory discovery, temporary files, and
        # platform process startup need these host values.
        PATH | HOME | USERPROFILE | SYSTEMROOT | SystemRoot | WINDIR | COMSPEC | PATHEXT | TMPDIR | TMP | TEMP | PWD)
            ;;

        # Cargo and nextest inject per-test metadata and binary paths. Dynamic
        # loader variables are required for linked test artifacts. Keep the
        # active Cargo cache for offline metadata and nested crate builds.
        # Where /bin/sh is dash (Ubuntu, CI), hyphenated names such as
        # CARGO_BIN_EXE_luchta-bash-worker are gone before this loop runs,
        # so tests read those paths with the compile-time env! (see AGENTS.md).
        CARGO | CARGO_HOME | CARGO_MANIFEST_DIR | CARGO_PKG_* | CARGO_BIN_EXE_* | CARGO_TARGET_TMPDIR | NEXTEST | NEXTEST_RUN_ID | NEXTEST_PROFILE | NEXTEST_VERSION | NEXTEST_WORKSPACE_ROOT | NEXTEST_BIN_EXE_* | NEXTEST_LD_* | NEXTEST_DYLD_* | LD_* | DYLD_*)
            ;;

        # Tests that build another crate with cargo (cargo_build_bin in
        # luchta-test-support) must keep the outer toolchain selection. Without
        # RUSTUP_TOOLCHAIN the rustc proxy obeys a rust-toolchain file inside a
        # dependency's registry source (the `pnp` crate pins 1.95.0),
        # auto-installs it, and the build fails.
        RUSTUP_TOOLCHAIN | RUSTUP_HOME)
            ;;

        # Coverage and the real-rclone suite are the two intentional ambient
        # customizations supported by this repository's test commands.
        LLVM_PROFILE_FILE | LUCHTA_TEST_RCLONE)
            ;;
        *)
            unset "$HERMETIC_ENV_NAME"
            ;;
    esac
done
IFS=$HERMETIC_SAVED_IFS
unset HERMETIC_ENV_ENTRY HERMETIC_ENV_NAME HERMETIC_SAVED_IFS

# A positive marker makes a missing/misconfigured wrapper fail loudly.
LUCHTA_TEST_HERMETIC_WRAPPER=1
export LUCHTA_TEST_HERMETIC_WRAPPER

exec "$@"
