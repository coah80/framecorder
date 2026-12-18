#!/bin/sh
set -eu

force=false
case "$#:${1-}" in
    0:) ;;
    1:--force) force=true ;;
    *) echo "usage: packaging/nightly.sh [--force]" >&2; exit 2 ;;
esac

cd "$(dirname "$0")/.."
exec </dev/null
run=$(gh run list --branch dev --status success --limit 30 --json databaseId,workflowName --jq '[.[] | select(.workflowName == "nightly")][0].databaseId | select(. != null)')
scheduled=$(gh run list --event schedule --status success --limit 30 --json databaseId,workflowName --jq '.[] | select(.workflowName == "nightly") | .databaseId')
for id in $scheduled; do
    [ "$id" -gt "${run:-0}" ] || break
    result=$(gh run view "$id" --json jobs --jq '.jobs[] | select(.name == "headset") | .conclusion')
    if [ "$result" = success ]; then
        run=$id
        break
    fi
    if [ "$result" = skipped ] && [ "$force" = false ]; then
        exit 0
    fi
done
[ -n "$run" ] || { echo "no successful nightly build found" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh run download "$run" --name headset --dir "$work/headset"
metadata="$work/headset/nightly.json"
commit=$(jq -er '.commit | select(test("^[0-9a-f]{7,40}$"))' "$metadata")
version=$(jq -er '
    select(.nightly_id == (.version | split("-nightly.")[1])) |
    select(.nightly_id | test("^[0-9]{8}\\.[0-9a-f]{7,40}$")) |
    select(.nightly_id | endswith("." + $sha)) |
    .version | select(test("^[0-9]+\\.[0-9]+\\.[0-9]+-nightly\\.[0-9]{8}\\.[0-9a-f]+$"))
' --arg sha "$commit" "$metadata")
tag=dev-build
if body=$(gh release view "$tag" --json body --jq .body 2>/dev/null); then
    existing=true
    if [ "$force" = false ] && printf '%s\n' "$body" | grep -Fq "at $commit ("; then
        exit 0
    fi
else
    existing=false
fi

installer=framecorder-installer.zst
(cd "$work/headset" && test -s "$installer" && test "$(sha256sum "$installer")" = "$(cat "$installer.sha256")") || {
    echo "installer checksum mismatch" >&2
    exit 1
}
set -- "$work/headset/$installer" "$work/headset/$installer.sha256"
for name in framecorder-arm64.tar.gz framecorder-setup.exe framecorder-desktop-macos.dmg framecorder-x86_64.AppImage; do
    if [ "$name" = framecorder-arm64.tar.gz ]; then
        file="$work/headset/$name"
    else
        gh run download "$run" --name "$name" --dir "$work/$name"
        file="$work/$name/$name"
    fi
    [ -s "$file" ] && [ ! -L "$file" ] || { echo "missing $name" >&2; exit 1; }
    rm -f "$file.sha256" "$file.sig"
    packaging/sign.sh "$file" "$version"
    set -- "$@" "$file" "$file.sha256" "$file.sig"
done

notes="nightly from dev at $commit ($version)"
if [ "$existing" = true ]; then
    gh release upload "$tag" --clobber "$@"
    gh release edit "$tag" --prerelease --target dev --title nightly --notes "$notes"
else
    gh release create "$tag" --prerelease --target dev --title nightly --notes "$notes" "$@"
fi
