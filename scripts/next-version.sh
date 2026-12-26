#!/bin/sh
# Prints the next release version (no leading v) from the Conventional Commit messages since the last v* tag, or
# nothing when there is nothing to release. Semver rules:
#   BREAKING CHANGE in the body, or "!" before the colon (feat!: ...)  -> major (minor while the major is 0)
#   feat: / feat(scope): ...                                            -> minor
#   anything else (fix:, docs:, chore:, or no type)                     -> patch
# With no v* tag yet, the first release is Cargo.toml's version.
set -eu
last=$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)
if [ -z "$last" ]; then
  sed -n 's/^version = "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p' Cargo.toml | head -n 1
  exit 0
fi
[ -n "$(git rev-list "$last..HEAD")" ] || exit 0
log=$(git log --format='%s%n%b%n--end--' "$last..HEAD")
bump=patch
if printf '%s\n' "$log" | grep -qE '^[a-zA-Z]+(\([^)]*\))?!:|^BREAKING[ -]CHANGE:'; then
  bump=major
elif printf '%s\n' "$log" | grep -qE '^feat(\([^)]*\))?:'; then
  bump=minor
fi
IFS=. read -r major minor patch <<V
${last#v}
V
case "$bump" in
  major) if [ "$major" -eq 0 ]; then minor=$((minor + 1)); patch=0; else major=$((major + 1)); minor=0; patch=0; fi ;;
  minor) minor=$((minor + 1)); patch=0 ;;
  patch) patch=$((patch + 1)) ;;
esac
echo "$major.$minor.$patch"
