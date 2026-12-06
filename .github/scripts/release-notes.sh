#!/usr/bin/env bash
# Release notes: the commits of the pull requests merged since the previous
# release, grouped by area, as markdown on stdout. The release job in ci.yaml
# puts them above GitHub's generated notes, which list the pull requests by
# their titles (one per release, as dev is squash-merged into main), so only
# commits that say more than that are listed. With none (a pull request is
# mostly one commit), it prints nothing.
#
#   .github/scripts/release-notes.sh <previous release tag> <release commit>
#
# The areas are the labels in .github/labeler.yaml: a commit goes under the
# first one whose files it touches (release-notes.jq). Needs the git history
# back to the previous release, gh (with GH_TOKEN) and yq.
set -euo pipefail

previous=$1
target=$2
repo=${GITHUB_REPOSITORY:?}
here=$(dirname "$0")

# Each commit on main since the previous release stands for the commits of
# the pull request it merged, or for itself when it was pushed directly.
# Merge commits (e.g. main merged into dev) are left out, and so are the
# commits a pull request's title already says: none is listed when it has
# just one, and not one whose subject is the title (give or take the version
# markers).
shas=()
while read -r commit; do
  prs=$(gh api "repos/$repo/commits/$commit/pulls" --jq '.[] | select(.merged_at != null) | .number')
  if [ -z "$prs" ]; then
    shas+=("$commit")
  fi
  for pr in $prs; do
    title=$(gh api "repos/$repo/pulls/$pr" --jq .title)
    while read -r sha; do
      shas+=("$sha")
    done < <(gh api --paginate "repos/$repo/pulls/$pr/commits" | jq -r -s --arg title "$title" '
      def plain: gsub("\\s*#(minor|major)"; "") | gsub("^\\s+|\\s+$"; "");
      [add[] | select((.parents | length) == 1)]
      | select(length > 1) | .[]
      | select((.commit.message | split("\n")[0] | plain) != ($title | plain))
      | .sha')
  done
done < <(git rev-list --reverse "$previous..$target")

# Each commit once, in order, with its subject and the files it changed.
commits=$(
  printf '%s\n' "${shas[@]}" | awk 'NF && !seen[$0]++' | while read -r sha; do
    gh api "repos/$repo/commits/$sha" --jq '{sha, subject: (.commit.message | split("\n")[0]), files: [.files[].filename]}'
  done | jq -s .
)

jq -r -n -f "$here/release-notes.jq" \
  --argjson commits "$commits" \
  --argjson labels "$(yq -o=json "$here/../labeler.yaml")" \
  --arg url "${GITHUB_SERVER_URL:-https://github.com}/$repo/commit"
