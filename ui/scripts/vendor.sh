#!/bin/sh
# The knowledge tree is dop's own file (packages/cli/ui/knowledge-tree.js) with a small patch that lets another page say
# its icons, intro and heading. Take a newer one:  scripts/vendor.sh <a devops-operator checkout>
set -eu
cd "$(dirname "$0")/.."
cp "$1/packages/cli/ui/knowledge-tree.js" web/knowledge-tree.js
patch web/knowledge-tree.js scripts/knowledge-tree.patch
