inactive() {
  if [ "${REQUIRE_PUBLISH:-false}" = true ]; then
    echo "::error::This event cannot authorize publication."
    exit 1
  fi
  printf 'publish=false\nprepare=false\n' >> "$GITHUB_OUTPUT"
  exit 0
}

case "$GITHUB_EVENT_NAME" in
  push|workflow_dispatch)
    [ "${REQUIRE_PUBLISH:-false}" != true ] || inactive
    [ "$GITHUB_REF" = "refs/heads/$BASE_BRANCH" ] || inactive
    printf 'publish=false\nprepare=true\n' >> "$GITHUB_OUTPUT"
    exit 0
    ;;
  pull_request) ;;
  *) inactive ;;
esac

jq -e --arg repo "$GITHUB_REPOSITORY" --arg base "$BASE_BRANCH" '
  .action == "closed" and .pull_request.merged == true
  and .pull_request.head.ref == "release/pending"
  and .pull_request.head.repo.full_name == $repo
  and .pull_request.base.repo.full_name == $repo
  and .pull_request.base.ref == $base
' "$GITHUB_EVENT_PATH" > /dev/null || inactive

number=$(jq -er '.pull_request.number | select(type == "number" and . > 0) | tostring' "$GITHUB_EVENT_PATH")
sha=$(jq -er '.pull_request.merge_commit_sha' "$GITHUB_EVENT_PATH")
head=$(jq -er '.pull_request.head.sha' "$GITHUB_EVENT_PATH")
[[ "$number" =~ ^[0-9]+$ ]]
[[ "$sha" =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]]
[[ "$head" =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]]
live=$(gh api "repos/$GITHUB_REPOSITORY/pulls/$number")
merged_at=$(jq -er \
  --arg repo "$GITHUB_REPOSITORY" --arg base "$BASE_BRANCH" \
  --arg sha "$sha" --arg head "$head" --argjson number "$number" '
  select(.number == $number and .state == "closed" and .merged == true
    and .merge_commit_sha == $sha and .head.sha == $head
    and .head.ref == "release/pending" and .head.repo.full_name == $repo
    and .base.ref == $base and .base.repo.full_name == $repo)
  | .merged_at | select(type == "string" and length > 0)
' <<< "$live")

base=$(jq -rn --arg value "$BASE_BRANCH" '$value | @uri')
gh api "repos/$GITHUB_REPOSITORY/compare/$sha...$base" |
  jq -e '.status == "ahead" or .status == "identical"' > /dev/null

for page in {1..20}; do
  closed=$(gh api "repos/$GITHUB_REPOSITORY/pulls?state=closed&base=$base&per_page=100&page=$page")
  jq -e 'type == "array"' <<< "$closed" > /dev/null
  superseded=$(jq -r --arg repo "$GITHUB_REPOSITORY" --arg base "$BASE_BRANCH" \
    --arg merged "$merged_at" --argjson number "$number" '
    any(.[]; .number != $number and .merged_at != null
      and .merged_at >= $merged and .head.ref == "release/pending"
      and .head.repo.full_name == $repo and .base.ref == $base
      and .base.repo.full_name == $repo)
  ' <<< "$closed")
  if [ "$superseded" = true ]; then
    echo "::error::A newer release PR supersedes this release."
    exit 1
  fi
  if [ "$(jq 'length' <<< "$closed")" -lt 100 ]; then
    printf 'publish=true\nprepare=false\n' >> "$GITHUB_OUTPUT"
    exit 0
  fi
done
echo "::error::Release authorization exceeded its bounded PR search."
exit 1
