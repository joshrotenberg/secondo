#!/usr/bin/env bash
# Creates the throwaway repository the tapes record in: one committed file
# and an uncommitted change to it with two bugs for the review to find.
set -euo pipefail

dir=${1:-/tmp/secondo-demo}
case $dir in
/tmp/secondo-demo*) ;;
*) echo "demo-repo.sh: refusing $dir; use a path under /tmp/secondo-demo" >&2; exit 1 ;;
esac
rm -rf "$dir"
mkdir -p "$dir"
cd "$dir"
git init -q
git config user.name demo
git config user.email demo@example.com

cat > pager.py <<'PY'
def page(items, page, size=20):
    """Return one page of items, counting pages from 1."""
    start = (page - 1) * size
    return items[start:start + size]
PY
git add pager.py
git commit -qm "add pager"

cat > pager.py <<'PY'
def page(items, page, size=20):
    """Return one page of items, counting pages from 1."""
    start = page * size
    return items[start:start + size + 1]


def page_count(total, size=20):
    return total // size
PY
