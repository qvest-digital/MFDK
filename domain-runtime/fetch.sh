#!/bin/sh
# Checks out release tag $2 of the git repository $1 into $4 and fails
# unless it is commit $3. Fetching the tag and comparing its commit checks
# both pins at once. The checkout keeps .git, so libmxl reports the commit
# in its full version.
set -eu

repository=${1:?} tag=${2:?} commit=${3:?} dest=${4:?}

git init -q "$dest"
git -C "$dest" fetch -q --depth 1 "$repository" "refs/tags/$tag"
got=$(git -C "$dest" rev-parse 'FETCH_HEAD^{commit}')
if [ "$got" != "$commit" ]; then
    echo "$tag of $repository is $got, the BOM pins $commit" >&2
    exit 1
fi
git -C "$dest" checkout -q FETCH_HEAD
