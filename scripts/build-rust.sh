#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
case "${1-}" in
    ""|--deploy) ;;
    *) echo "usage: $0 [--deploy]" >&2; exit 2 ;;
esac
cargo build --release --locked --bins
target=${CARGO_TARGET_DIR:-target}/release
"$target/direct-send" --self-test
mkdir -p bin
stage=$(mktemp -d bin/.rust-build.XXXXXXXX)
restore=0
cleanup() {
    if [ "$restore" = 1 ]; then
        mv -f "$stage/previous" bin/direct-send || exit 1
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
for name in direct-send kakaotalk-mcp; do
    install -m 755 "$target/$name" "$stage/$name"
    if [ "$name" = direct-send ]; then
        codesign --force --sign - --identifier direct-send "$stage/$name"
    fi
    codesign --verify "$stage/$name"
done
clang -O3 -Wno-deprecated-declarations -pthread src/recover_local_id.c -o "$stage/recover_local_id"
if [ "${1-}" = --deploy ]; then
    test -f bin/direct-send
    ln bin/direct-send "$stage/previous"
    restore=1
fi
mv -f "$stage/direct-send" bin/direct-send
if [ "$restore" = 1 ]; then
    bin/direct-send --check-accessibility
fi
mv -f "$stage/recover_local_id" bin/recover_local_id
mv -f "$stage/kakaotalk-mcp" bin/kakaotalk-mcp
restore=0
