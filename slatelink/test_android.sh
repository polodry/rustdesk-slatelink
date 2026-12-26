#!/usr/bin/env bash
# Pure Kotlin tests. Requires kotlinc and java, no Android emulator.
set -euo pipefail
cd "$(dirname "$0")/../flutter/android/app/src"
src=main/kotlin/dev/slatelink/s9
tests=test/kotlin/dev/slatelink/s9
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
kotlinc "$src"/{FrameClock,InputFilter,InputTiming,MediaSource,RtpReorder}.kt "$tests"/*Test.kt -include-runtime -d "$tmp/tests.jar"
for test in "$tests"/*Test.kt; do
    java -cp "$tmp/tests.jar" "dev.slatelink.s9.$(basename "$test" .kt)Kt"
done
