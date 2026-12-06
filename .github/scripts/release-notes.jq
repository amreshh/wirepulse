# The markdown of release-notes.sh: $entries, in order, under a heading per
# area, then a link to everything between the two releases. An entry is a
# pull request ({pr, subject: its title, files}) or a commit ({sha, subject,
# files}), its files [{name, lines}]: each file it changed, and how many lines.
# $labels: .github/labeler.yaml as JSON, whose order is the areas' (and their
# headings'). $repo_url: the repository's address. $previous and $tag: the two
# releases' tags (or the new release's commit).

# Headings for the labels; any other label is used as it is.
def heading:
  {security: "Security", image: "Container image", protos: "Hubble protos",
   backend: "Backend", frontend: "Frontend", common: "Shared logic",
   deploy: "Kubernetes", ci: "CI", dependencies: "Dependencies",
   docs: "Docs", other: "Other"}[.] // .;

# A labeler glob as a regex: ** spans folders, * and ? stay within one, and
# names starting with a dot match too (labeler's dot: true).
def glob_re:
  "^" + (gsub("(?<c>[.+^$(){}|\\[\\]\\\\])"; "\\\(.c)")
    | gsub("\\*\\*/"; "\u0001") | gsub("\\*\\*"; "\u0002")
    | gsub("\\*"; "[^/]*") | gsub("\\?"; "[^/]")
    | gsub("\u0001"; "(.*/)?") | gsub("\u0002"; ".*")) + "$";

# Without the version markers: they tell CI what to bump (ci.yaml), not the
# reader what changed.
def plain: gsub("\\s*#(minor|major)"; "") | gsub("^\\s+|\\s+$"; "");

# How much a changed file counts: its changed lines, at least one (so a renamed
# or binary file counts too), and just one for a lock file (Cargo.lock,
# package-lock.json…), whose size says nothing about the change.
def weight:
  if .name | test("(^|/)([^/]*\\.lock|package-lock\\.json|pnpm-lock\\.yaml)$") then 1
  else [.lines, 1] | max end;

# Where an entry links to: its pull request, or its commit.
def link:
  if .pr then "[#\(.pr)](\($repo_url)/pull/\(.pr))"
  else "[\(.sha[0:7])](\($repo_url)/commit/\(.sha))" end;

# Each label's globs as regexes, in the file's order.
[$labels | to_entries[]
  | {label: .key, res: [.value[] | .["changed-files"][]? | .[] | (arrays[], strings) | glob_re]}
] as $areas
| ([$areas[].label] + ["other"]) as $order

# The area a file is in: the first whose globs match it.
| def file_area: . as $name
    | first($areas[] | select(any(.res[]; . as $re | $name | test($re))) | .label) // "other";

# Where an entry goes: the area most of its changed lines are in (weight), the
# earlier one on a tie. Files in no area only count when they're all it changed.
  def area:
    [.[] | {area: (.name | file_area), lines: weight}] as $files
    | ([$files[] | select(.area != "other")] | if length > 0 then . else $files end) as $counted
    | if ($counted | length) == 0 then "other"
      else
        [$order[] as $a | {area: $a, lines: ([$counted[] | select(.area == $a) | .lines] | add // 0)}]
        | (map(.lines) | max) as $most
        | first(.[] | select(.lines == $most) | .area)
      end;

[$entries[] | . + {area: (.files | area)}] as $listed
| if ($listed | length) == 0 then empty
  else
    "## What's Changed",
    ($order[] as $a
      | [$listed[] | select(.area == $a)]
      | select(length > 0)
      | "", "### \($a | heading)", "",
        (.[] | "- \(.subject | plain) (\(link))")),
    "",
    "**Full Changelog**: \($repo_url)/compare/\($previous)...\($tag)"
  end
