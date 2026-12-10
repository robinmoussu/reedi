#!/usr/bin/env bash
# Create in `directory` a small repository whose interactive rebase is stopped at an `edit`, with
# uncommitted changes, to look at how `reedi` displays a rebase: the replayed commits hidden above
# `index`, then the remaining todo list, whose entries use every action, with comment lines.
# usage: etc/demo-rebase.sh directory
set -euo pipefail

if [ $# -ne 1 ]; then
    echo "usage: $0 directory" >&2
    exit 2
fi
directory=$1
if [ -e "$directory" ] && [ -n "$(ls -A "$directory")" ]; then
    echo "$directory is not empty" >&2
    exit 1
fi
mkdir -p "$directory"
cd "$directory"

# The same dates at each run.
export GIT_AUTHOR_DATE="2026-12-10T12:00:00+01:00"
export GIT_COMMITTER_DATE=$GIT_AUTHOR_DATE

git init --quiet --initial-branch=main
git config user.name Demo
git config user.email demo@example.invalid
git config commit.gpgsign false

# Append `line` to `file`, then commit it with `message`, and print the hash of the commit.
# usage: commit file line message
commit() {
    echo "$2" >> "$1"
    git add "$1"
    git commit --quiet --message="$3"
    git rev-parse HEAD
}

commit notes.txt "Call the bank" "Add the notes" > /dev/null
commit list.txt "Shopping list" "Start the shopping list" > /dev/null
git branch --quiet upstream
git branch --quiet --set-upstream-to=upstream
bread=$(commit list.txt "Bread" $'Add bread\n\nWe ran out yesterday.')
cheese=$(commit list.txt "Cheese" "Add cheese")
plumber=$(commit notes.txt "Call the plumber" "Remember the plumber")
dates=$(commit list.txt "Dates" "Add dates")
git switch --quiet --create topic
topic=$(commit topic.txt "Topic" "Start the topic")
git switch --quiet main
eggs=$(commit list.txt "Eggs" $'Add eggs\n\nA dozen.')
plants=$(commit notes.txt "Water the plants" "Remember the plants")

# Stop after replaying the first two commits; the todo list is written below.
GIT_SEQUENCE_EDITOR="printf 'pick $bread Add bread\nedit $cheese Add cheese\n' >" \
    git rebase --quiet --interactive upstream 2> /dev/null

# git removes the comment lines of the todo list it writes: they are written directly.
cat > .git/rebase-merge/git-rebase-todo <<EOF
reword $plumber Remember the plumber
# this comment after a pick-like entry is not shown
squash $dates Add dates
fixup $eggs Add eggs
exec ls -l
# list the files to check the squash
# (two comment lines)

break
# look at the result before continuing
pick $plants Remember the plants
label before-topic
reset before-topic
merge -C $topic topic
update-ref refs/heads/topic
drop $topic Start the topic
EOF

# Changes in the index and in the working directory.
echo "Call the electrician" >> notes.txt
git add notes.txt
echo "Butter" >> list.txt
