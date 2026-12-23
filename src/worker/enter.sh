# Runs this script again where the files of the action are all there is: they have the
# paths of the client, and nothing of the worker can take the place of one that is missing.
# Needs unprivileged namespaces. Without them, the rest runs below $R instead.
ROOT=$(pwd -P); R=$ROOT; K=$ROOT/.kiri; unshare=$(command -v unshare)
if [ "$1" = inside ]; then
    mkdir -p "$ROOT/dev" "$ROOT/proc" "$ROOT/tmp" &&
        mount --rbind /dev "$ROOT/dev" && mount --rbind /proc "$ROOT/proc" || exit
    R=; : >"$K/inside"
elif "$unshare" -rm --root=/ --wd=/ true 2>/dev/null; then
    "$unshare" -rm /bin/sh "$K/run.sh" inside 2>"$K/refused"
    rc=$?
    [ ! -e "$K/inside" ] || { cat "$K/refused" >&2; exit $rc; }
fi
link() {
    mkdir -p "$ROOT${2%/*}"
    case $1 in /*) ln -s "$R$1" "$ROOT$2" ;; *) ln -s "$1" "$ROOT$2" ;; esac
}
