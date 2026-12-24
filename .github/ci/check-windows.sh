#!/usr/bin/env bash
set -euo pipefail

# Git Bash receives native paths. The child must be a working Windows executable.
[[ $GIHON_POLICY == run-native ]]
program="$(cygpath -u "${GIHON_DEP_compile:?}")/native.exe"
[[ $("$program") == 'hello from native' ]]
