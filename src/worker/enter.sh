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
link() { mkdir -p "$ROOT${2%/*}"; ln -s "$1" "$ROOT$2"; }
