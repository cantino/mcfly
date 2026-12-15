#!/usr/bin/env bash
# Script for building your rust projects.
set -e

source ci/common.bash

# $1 {path} = Path to cross/cargo executable
CROSS=$1
# $1 {string} = <Target Triple>
TARGET_TRIPLE=$2

required_arg $CROSS 'CROSS'
required_arg $TARGET_TRIPLE '<Target Triple>'

# Integration tests may spawn the target binary through CARGO_BIN_EXE_*,
# which cannot run when the target differs from the host architecture.
$CROSS test --target $TARGET_TRIPLE --lib --bins
$CROSS test --target $TARGET_TRIPLE --all-features --lib --bins
