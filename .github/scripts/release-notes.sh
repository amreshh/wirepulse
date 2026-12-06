#!/usr/bin/env bash
# Release notes: what changed since the previous release, by area, as markdown
# on stdout. Each pull request merged since then is listed once, by its title,
# and after it those of its commits that say more than the title: none when it
# has just one, and not one whose subject is the title (give or take the
# version markers). A commit pushed straight to main is listed by its subject.
# It's the release's only list of changes, so nothing is listed twice: the
# release job in ci.yaml falls back to GitHub's generated notes (the pull
# requests by title, in one list) only when this prints nothing or fails.
#
#   .github/scripts/release-notes.sh <previous release tag> <release commit> [<release tag>]
#
# The areas are the labels in .github/labeler.yaml: each entry goes under the
# one most of its changed lines are in (release-notes.jq). The release tag is for
# the Full Changelog link (the commit, if it's left out). Needs the git history
# back to the previous release, gh (with GH_TOKEN), jq and yq (mikefarah's).
set -euo pipefail

previous=$1
target=$2
tag=${3:-$target}
repo=${GITHUB_REPOSITORY:?}
here=$(dirname "$0")

# A commit as an entry: its subject, and the files it changed with how many
# lines of each.
commit_entry() {
  gh api "repos/$repo/commits/$1" --jq '{sha, subject: (.commit.message | split("\n")[0]), files: [.files[] | {name: .filename, lines: .changes}]}'
}

# Each commit on main since the previous release stands for the pull request
# it merged, or for itself when it was pushed directly. Merge commits (e.g.
# main merged into dev) are left out, and a pull request is listed once,
# however many of its commits are on main.
entries=()
declare -A listed_prs=() listed_shas=()
while read -r commit; do
  prs=$(gh api "repos/$repo/commits/$commit/pulls" --jq '.[] | select(.merged_at != null) | .number')
  if [ -z "$prs" ]; then
    entries+=("$(commit_entry "$commit")")
  fi
  for pr in $prs; do
    if [ -n "${listed_prs[$pr]:-}" ]; then
      continue
    fi
    listed_prs[$pr]=1
    title=$(gh api "repos/$repo/pulls/$pr" --jq .title)
    # Its commits (not merges), and whether each is the one its title says.
    commits=$(gh api --paginate "repos/$repo/pulls/$pr/commits" | jq -c -s --arg title "$title" '
      def plain: gsub("\\s*#(minor|major)"; "") | gsub("^\\s+|\\s+$"; "");
      [add[] | select((.parents | length) == 1)
        | {sha, titled: ((.commit.message | split("\n")[0] | plain) == ($title | plain))}]')
    count=$(jq length <<< "$commits")
    titled=$(jq -r '.[] | select(.titled) | .sha' <<< "$commits")
    # The pull request goes under the area of the commits its title says, or
    # of all its files when it has just one commit or none of them says it.
    if [ "$count" -gt 1 ] && [ -n "$titled" ]; then
      files=$(for sha in $titled; do commit_entry "$sha"; done | jq -c -s '[.[].files[]]')
    else
      files=$(gh api --paginate "repos/$repo/pulls/$pr/files" --jq '.[] | {name: .filename, lines: .changes}' | jq -c -s .)
    fi
    entries+=("$(jq -n -c --argjson pr "$pr" --arg title "$title" --argjson files "$files" '{pr: $pr, subject: $title, files: $files}')")
    if [ "$count" -gt 1 ]; then
      for sha in $(jq -r '.[] | select(.titled | not) | .sha' <<< "$commits"); do
        if [ -z "${listed_shas[$sha]:-}" ]; then
          listed_shas[$sha]=1
          entries+=("$(commit_entry "$sha")")
        fi
      done
    fi
  done
done < <(git rev-list --reverse --no-merges "$previous..$target")

jq -r -n -f "$here/release-notes.jq" \
  --argjson entries "$(printf '%s\n' "${entries[@]}" | jq -s .)" \
  --argjson labels "$(yq -o=json "$here/../labeler.yaml")" \
  --arg repo_url "${GITHUB_SERVER_URL:-https://github.com}/$repo" \
  --arg previous "$previous" \
  --arg tag "$tag"
