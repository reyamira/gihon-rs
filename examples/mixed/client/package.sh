set -eu
echo client >>invocations.log
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --format=gnu \
    -cf "$GIHON_OUTPUT" -C client main.swift
