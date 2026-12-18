#!/bin/sh
set -eu

cargo build --release --locked

app=target/release/Nook.app
version=$(target/release/nook --version | cut -d' ' -f2)

rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp Info.plist "$app/Contents/"
cp target/release/nook "$app/Contents/MacOS/"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$app/Contents/Info.plist"
