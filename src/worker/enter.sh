# Runs this script again where the files of the action are all there is: they have the
# paths of the client, and nothing of the worker can take the place of one that is missing.
ROOT=$(pwd -P); K=$ROOT/.kiri; unshare=$(command -v unshare)
if [ "$1" != inside ]; then
    "$unshare" -rm --root=/ --wd=/ true || exit 124
    exec "$unshare" -rm /bin/sh "$K/run.sh" inside
fi
place && mkdir -p "$ROOT/dev" "$ROOT/proc" "$ROOT/sys" "$ROOT/tmp" "$K/out" &&
    mount --rbind /dev "$ROOT/dev" && mount --rbind /proc "$ROOT/proc" &&
    mount --rbind /sys "$ROOT/sys" || exit 124
# What the machine of the user says there.
for file in "$K"/proc/*; do
    [ ! -e "$file" ] || mount --bind "$file" "$ROOT/proc/${file##*/}" || exit 124
done
link() { mkdir -p "$ROOT${2%/*}"; ln -s "$1" "$ROOT$2"; }
# Nobody can write anywhere but in these folders. If that cannot be had, `watch` tells who tried.
shut() {
    mount --rbind "$ROOT" "$ROOT" || return
    for dir; do [ ! -d "$ROOT$dir" ] || mount --bind "$ROOT$dir" "$ROOT$dir"; done
    mount -o remount,bind,ro "$ROOT"
} 2>/dev/null
# Nobody can write in these.
close() {
    for dir; do
        mount --bind "$ROOT$dir" "$ROOT$dir" && mount -o remount,bind,ro "$ROOT$dir"
    done
} 2>/dev/null
