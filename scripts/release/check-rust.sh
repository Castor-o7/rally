#!/usr/bin/env bash
# Stops a release build that isn't made with the Rust every release is made with, so that two builds give the same
# bytes and nobody ships an untried compiler by updating theirs (RAL-324).
# To change it, change the number, and run test-package.sh on a package made with it.
set -euo pipefail

# Not 1.99.0: it can get wrong what a Rust function returning true or false gives to C (rust-lang/rust#163911).
wanted=1.100.0

got=$(rustc --version | cut -d' ' -f2)
[ "$got" = "$wanted" ] || {
  echo "check-rust: a release is built with Rust $wanted, and this is $got. With rustup: RUSTUP_TOOLCHAIN=$wanted" >&2
  exit 1
}
