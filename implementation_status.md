Prototype
=========

The software (named "reedi") is in Rust (rust-version: 1.100, edition: 2024). 3rd party dependencies
are preferred over hand-written code. Everything implemented comes with a test (unit test or
integration test, whichever makes the most sense).

 - unless specified, config file is unused in the prototype, all settings use their default value
 - each version should be as simple as possible to implement what is required, but keep in mind the
   future modification needed for next versions. Most notably dependencies should not be changed
   between versions, just added.
 - If the terminal is too small to fit the whole layout, it is cropped (ignore this non-usecase),
   except for the text areas too narrow to be wrapped (see "Line wrapping" in the README)

All git-related parsing/display is done using `gix`, but when `gix` lacks the functionality:
 - `reedi-gix-compat` provides it, by running `git` (if fast enough), with libc, or with code
   rewritten by hand. `reedi` never runs `git` directly, except in its tests.
 - all of those should be seen as technical debt, and when a new version of `gix` gains that
   functionality, the associated code should be removed
 - each of those should be documented in `reedi-gix-compat/compatibility.md`
 - each commit that introduces a new compatibility shim should contain
   `Added git compatibility shim:` followed by a list of short descriptions of each compatibility
   shim added, one per line

All terminal handling is done using `crossterm` (through `ratatui`), but when `crossterm` lacks the
functionality:
 - `reedi-crossterm-compat` provides it. `reedi` never writes escape sequences directly.
 - all of those should be seen as technical debt, and when a new version of `crossterm` gains that
   functionality, the associated code should be removed
 - each of those should be documented in `reedi-crossterm-compat/compatibility.md`
 - each commit that introduces a new compatibility shim should contain
   `Added crossterm compatibility shim:` followed by a list of short descriptions of each
   compatibility shim added, one per line

The keys written in Vim's key notation are parsed by `modalkit-key`, a crate extracted from
`modalkit` in a fork (the `modalkit` submodule):
 - the fork should be seen as technical debt, and when `modalkit` publishes an equivalent crate,
   the submodule should be replaced by it
 - the changes of the fork are documented in `etc/modalkit-compatibility.md`

The diff model does not depend on the library used to access git data.

version 0.0.0: general structure
--------------------------------

 - [x] Display only realistic fake Rust fixed values for a single fake commit, but with real logic
   to fill them (real data model, and real rendering, only the data is fake):
   - [x] $hash
   - [x] $commit_subject
   - [x] $author
   - [x] $date (using `dd/mm/yyyy` format)
   - [x] extra header field (tags, branches, what `git log --pretty='%d'` generates). Use `(HEAD ->
     main, tag: v1.0, origin/main)` for the fake data.
   - [x] $commit_message_body
   - [x] 2 hunks, same file (both halves with fake line numbers), fake file name
 - [x] status bar display the current mode (`Review` only for the moment)
 - [x] Hunks do not have any diff logic, nor line wrapping support the fake data is short enough
   with no unpaired lines
 - [x] no cursor yet
 - [x] No semantic/diff syntax highlighting yet (nor extra symbol like `+/-` on the diff), but other
   colored elements are colored (using git default colors)
 - [x] display the screen, crop if too big, wait for any key to be pressed, then exit

version 0.0.1: minimal interactivity
------------------------------------

 - [x] add cursor (no editable-area highlight support)
 - [x] fake data update:
   - [x] Add a second (older) commit with 2 modified files and 1+3 hunks
 - [x] Review mode
   - [x] scrolling works if all the text doesn’t fit in a single screen
   - [x] `j`/`k` and `up`/`down`
   - [x] `q`/`ctrl+c` exit (no confirmation)
   - [x] `ctrl+z` put the application in the background
   - [x] all other keys are inactive

version 0.0.2: invisible characters
-----------------------------------

 - [x] fake data update:
   - [x] an older commit with all invisible characters combinations in between normal text
   - [x] a line made only of right-to-left text
 - [x] add support for invisible characters
   - [x] tabs are expanded up to 4 spaces (the first char being its replacement char), so that it
     aligns with columns that are multiple of 4
   - [x] a left-to-right mark is put after the first character of each row and after the last
     character of each column

version 0.0.3: line wrapping
----------------------------

 - [x] fake data update, in a new oldest commit, whose lines are wrapped in the 110 columns wide
   snapshots:
   - [x] long lines on both side (including a word wider than its text area, so that it is split)
   - [x] a line with tab at multiple places to validate that tab alignment is valid
   - [x] a line with wide characters (CJK and emoji)
   - [x] a line starting with right-to-left text, and ending with left-to-right script
   - [x] a line starting with left-to-right, and ending with right-to-left text script
   - [x] a line made only of right-to-left text, long enough to be wrapped
   - [x] a line with multiple trailing spaces
   - [x] a line with multiple trailing tabs
   - [x] a line with multiple trailing spaces and trailing tab
   - [x] a line with multiple spaces in the middle, at a break
   - [x] a line with a tab followed by multiple spaces, at a break
 - [x] line wrapping support (both left and right side)
   - [x] the `↵` marker is in the last column of each half, on each row followed by a continuation
     row
   - [x] on continuation rows, the line number column (`│    │`) is displayed without number
   - [x] if one side wraps on more rows than the other, the shorter side is padded with rows
     displaying only the line number column without number
   - [x] the header, the commit message and the file names are wrapped too (without `↵` marker)
   - [x] RTL scripts are broken in memory order and reordered by the terminal (validated manually
     using the fake data, the right-to-left part of a text area can be displayed on either side)
   - [x] a tab that is the last character before a break is displayed as `⇥` alone
   - [x] Trailing whitespace is highlighted, wrapped, and not hidden
   - [x] dimmed ∙ on spaces before a break, except if it is the only space or U+2800 around the
     break, which is then not displayed (unless trailing)
   - [x] spaces that don't fit are moved to the next row
   - [x] a tab after a break is shown normally (⇥ plus padding)
   - [x] U+2800 at the end or at the beginning of a row because of a wrap is displayed as a dimmed
     `∙`, except if it is the only space or U+2800 around the break, which is then not displayed
     (unless trailing)
   - [x] a trailing U+2800 is part of the trailing whitespace (bold red `∙`), even without wrap
   - [x] in the header, tab stops are counted from the start of the row (not from the start of each
     field)
   - [x] in the header, the spaces between the fields are never replaced, even next to a break
   - [x] break opportunities are computed on the original text, and the replacement character of
     the last character before a break stays on the row before the break if it fits
 - [x] a text area too narrow to display a grapheme cluster of its line:
   - [x] in a diff, a clear error message is displayed in place of the hunk
   - [x] elsewhere, `reedi` exits with a clear error message
   - [x] if the error message displayed in place of the hunk cannot be displayed, `reedi` exits
     with a clear error message
 - [x] the cursor moves row by row
 - [x] when the width of the screen changes, the cursor stays at the same screen position, on the
   row displaying the character that was the first of its row (the one of the right half of a diff
   if it displayed text on that row, otherwise the one of the left half)

version 0.0.4: diff-aware internal architecture
-----------------------------------------------

 - [x] fake data update (new oldest commit):
   - [x] full fake files are now used. The diff is computed automatically. Commits stay independent.
     Fake commit information contains the summary, body, author, email, date
   - [x] an addition-only and a deletion-only block of lines (unpaired lines)
   - [x] another file in another language (shell)
   - [x] an added, a deleted and a renamed file, and a file without newline at its end
   - [x] renames are declared explicitly in the fake data (old path → new path), not detected
   - [x] two very short files: a binary file (containing a NUL byte), and a file that is not valid
     UTF-8
   - [x] the fake data already knows which files are binary (in the future it will come from git
     and `.gitattributes`)
   - [x] a file with a missing newline in the before state and not after
 - [x] real diff support
   - [x] the diff is computed with `gix` (its blob diff, `imara-diff`), which will also be used for
     the word-level diff and to access git
   - [x] removed and added lines are paired like `delta`
   - [x] line numbers colors: red/green for modified lines, gray for unmodified lines (like `delta`)
   - [x] line content colors: red/green background for modified lines (unlike `delta` where
     sometimes the background is not present)
   - [x] unpaired lines have a blank filler on the other side, with `│` borders and an empty line
     number column, like `delta`
   - [x] added, deleted, binary file changed and renamed files use the same kind of display as
     `delta`
   - [x] binary files only display their file name, as `$file (binary file)` (like `delta`), with no
     hunks
   - [x] whether a file is valid UTF-8 is checked by `reedi`. Files that are not only display their
     file name, as `$file (invalid utf-8 content)` (with the error color), with no hunks
   - [x] if only one side is missing the newline at the end of the file, the last lines are paired,
     and the half missing it has an extra row below the last line of both sides, displaying
     `\ No newline at end of file` in the error color, with an empty line number column
   - [x] added/deleted files still use the 50/50 split, with an empty side (like unpaired lines)

version 0.0.5: theming
----------------------

 - [x] config file:
   - [x] the config file is `$XDG_CONFIG_HOME/reedi/config.toml` (`~/.config/reedi/config.toml`
     if unset)
   - [x] a missing file, or a file without the preference key, means the preference is unset
   - [x] an unreadable file, an invalid TOML file, or an invalid value makes `reedi` exit with a
     clear error message
   - [x] a warning is displayed if an unknown preference key is used
     - [x] it is displayed at startup in a modal over the commits (instead of the standard error
       output), closed by any key press, which does nothing else
     - [x] its title is `Unknown key in config file: $path`, then each unknown key is on its own
       line: ``line $line: `$key = $value` ``. Long lines are wrapped
     - [x] the modal is centered, as wide as its content (at most the width of the screen), with
       its border with heavy lines in the error style on the default background, and its title in
       the error style in reverse video (bright red background). Its inside has the default
       background
     - [x] inside the border, there is a blank row above and below the content
     - [x] `Press any key to close` is centered in the bottom border, in the error style (the
       modal is at least wide enough to display it)
     - [x] the status bar keeps displaying the current mode
 - [x] read theme preference from config file:
   - [x] the preference is `colorscheme = "light" | "dark" | "monochrome"`
 - [x] if preference is unset, detect terminal color theme (with `terminal-colorsaurus`, like
   `delta`, dark if it cannot be detected) to choose between the light and dark theme
   - [x] the detection is done once, before entering the alternate screen
 - [x] all styles are grouped in a `Theme` (one per theme: dark, light and monochrome), built once
   and given to the rendering. Later versions will fill it from the git configuration and the
   syntax highlighting theme
   - [x] dark: the current colors
   - [x] light: the git colors (hash, author, date, decorations, file name, rules, `↵` marker,
     errors, invisible characters) are the same as in dark. The other colors are the defaults of
     `delta` in light mode, or their light equivalent:
     - removed line background: `#ffe0e0`, added line background: `#d0ffd0`
     - removed line number: red, added line number: green, unchanged line number: `#dddddd`
     - cursor row background: 254
     - dimmed whitespace: 250
   - [x] monochrome: no color, only the terminal default foreground and background (bold is
     kept). The row of the cursor uses reverse video, and the mode name in the status bar uses
     reverse video and bold
 - [x] snapshot testing uses the `monochrome` theme, that only uses black and white
   - [x] snapshots stay color independent (they only contain the text)
 - [x] dedicated unit tests testing for color validate both light and dark themes
   - [x] the existing color tests are run for both the light and dark themes (not duplicated)

version 0.0.6: internal tooling
-------------------------------

 - [x] pure refactor, acceptance tests shouldn’t change

First commit containing only the change needed to support proper date parsing:
 - [x] parsed as git would, displayed as git would
 - [x] full hash (fake data) -> short hash (display) conversion (use 7 char for fake commits)
 - [x] all date formats supported by `git commit --date $date` (fake data) -> displayed date
 - [x] The binary should have a hidden `--fake` option that displays the fake commits. Currently
   it is also the default behavior, but in the future when the real data will be used, this
   option will be useful
 - [x] add hidden `--fake-now` (same input format as `git commit --date`) and `--fake-timezone`
   (IANA name or fixed offset) options to set the current date and timezone used to resolve
   relative dates and dates without an offset in the fake data, and to display dates in the
   `relative`, `human` and `local` formats (defaulting to the current date and timezone).
   Snapshots should use those options (or the internal mechanism). Using `--fake-now` or
   `--fake-timezone` without `--fake` is an error
 - [x] add a visible `--date-format` option, accepting the same values as `git log --date=`
   (`default`, `iso`, `iso-strict`, `rfc`, `short`, `relative`, `local`, `human`, `unix`, `raw`,
   `format:<strftime>`):
   - the `-local` variant of each format (except `local`), like `iso-local` or
     `format-local:<strftime>`
   - the aliases `iso8601`, `iso8601-strict` and `rfc2822`
   - `auto:<format>`, which is always `<format>`, since the output is always a terminal
   - if unset, the `log.date` setting of the git configuration is used (read like `git log` does:
     from the repository of the current directory, or only the global and system configuration
     outside a repository), and if it is unset too, `human`
   - `format:<strftime>` uses the `strftime` of the C library, with the time locale (`LC_TIME`)
     of the environment, like git
   - snapshots use `format:%d/%m/%Y`, so that they don't change

Second commit with only the restructuring of fake data:
 - [x] fake data should be plain text files whose data is read at compile time and embedded in the
   binary
 - [x] fake commit data should be in
   `etc/fake_commits/${reverse_order}_${descriptive_commit_name}/`:
   - `$reverse_order`: index of the commit, starting from `00`, corresponding to the reverse order
     in which commits are displayed (so that most recently added test will get a higher number, and
     be displayed first without renumbering index of existing fake commits)
   - `$descriptive_commit_name`: short descriptive name of the commit content
 - [x] each commit folder should contain:
   - [x] a metadata.toml file containing
     - commit hash (full hash), author, mail, date (absolute, as `git log --date=iso`), decorations
       (structured format: maybe empty string for head, and array for local_branches,
       remote_branches, and tags), message subject, message body
     - any relevant toml comments for that fake commit
     - `gitattributes` (using the full name for each file, so before/after can be
       differentiated)
   - [x] all files in the before/after versions, named `$id_$version_$path`, where:
     - `$id`: index of the pair, starting from `01` (the files are displayed sorted by path, like
       git)
     - `$version`: "before" or "after" (a "before" file without "after" is a deletion, the reverse
       is an addition, multiple "before"/"after" with the same `id` should fail tests)
     - `$path`: path of the file in the fake commit (use `__` for path separation)
 - [x] `etc/fake_commits/**` is covered by a single glob in `.gitattributes` (`-text -whitespace`)
   and `.editorconfig`, so that git and editors never modify the bytes of the fake data
   (`conflict-marker-size=100`, so that `git diff --check` ignores its conflict markers)

version 0.0.7: interactivity
----------------------------

 - [x] The content of the status bar (after the mode, separated from it by one blank column) is in
   gray:
   - [x] by default it displays `commit $x/$y: $short_hash $summary`, where `x` is the 1-based index
     of the commit the cursor is on and `y` the number of commits displayed (not the number of
     commits of the repository), and it is updated when the cursor moves
     - [x] the separator line between two commits is the first line of the next commit
     - [x] `$summary` is displayed as is (no replacement of the invisible characters), preceded by
       a left-to-right mark (U+200E), so that the right-to-left text of the summary does not move
       the rest of the status bar
   - [x] if the content does not fit, it is cropped at the end of the status bar and its last
     column displays `…`
   - [x] the gray is a `Theme` style: `Indexed(248)` in dark, `Indexed(240)` in light, no color in
     monochrome
   - [x] in light mode, the whole status bar, but the mode, has a light gray background
     (`Indexed(252)`)
   - [x] the snapshots do not contain the status bar (it has its own tests), so that they do not
     change when the commits or the cursor change
 - [x] fake data update (3 new commits, displayed first), each very short (one file with one line
   before and one after, in plain ASCII), only their summary differs:
   - [x] a commit whose summary is fully in a RTL language (Hebrew)
   - [x] a commit whose summary is RTL Arabic then LTR
   - [x] a commit whose summary is LTR then RTL Arabic

 - [x] Content of the status bar update:
   - [x] while a number is pending (see "number prefix" below), it displays `The next command will
     be repeated <n> times` instead, in gray (`<n>` is the number as typed, without
     its leading zeros; it always says `times`, also for 1)
 - [x] `ctrl+e`/`ctrl+y` move the screen one line down/up (and move the cursor if it would have gone
   closer to the top/bottom of the screen than the scrolloff margin)
   - [x] the screen stops at both ends, like `less`
   - [x] the cursor follows the scroll only when it is inside the scrolloff margin; otherwise it
     keeps its distance from the top/bottom of the screen
 - [x] `d`/`u` or `ctrl+d`/`ctrl+u` move half a screen (`height / 2` rows, `height` excluding the
   status bar) down/up: both the screen, like `ctrl+e`/`ctrl+y`, and the cursor, like `j`/`k`, move
   by that amount (the cursor does not move more because of the scroll)
   - [x] when the last row (for `d`) or the first row (for `u`) is displayed, nothing moves anymore
   - [x] if the screen can only scroll partially, the cursor moves by the same (shorter) amount
 - [x] `g`/`G` move the cursor to first/last line (`G`: last row of the last commit; the screen
   scrolls just enough to show it)
 - [x] `J`/`K` or `ctrl+down`/`ctrl+up` jump to the header row of the next/previous commit
   - [x] `K` on a row of a commit goes to its header row, and on its header row goes to the header
     row of the previous commit
   - [x] on the separator line of a commit (which is the first line of that commit, above its header
     row), `K` goes to the header row of the previous commit and `J` to the header row of the
     following commit: with the cursor on the separator line of the commit 5, `K` goes to the header
     row of the commit 4 and `J` to the one of the commit 6
   - [x] on the last/first commit, the cursor doesn't move, but its row is scrolled to the top of
     the screen, below the scrolloff margin
 - [x] number prefix:
   - [x] repeats `j`/`k`, `up`/`down`, `ctrl+e`/`ctrl+y`, `d`/`u`, `ctrl+d`/`ctrl+u`, `J`/`K`,
     `ctrl+down`/`ctrl+up`
   - [x] `${number}g`/`${number}G`: 1-based row from the top (like `${number}G` in vim)
   - [x] a number too large goes to the last row (`g`/`G`), or clamps to the last/first commit
     (`J`/`K`)
   - [x] a leading `0` is ignored, `0` alone does nothing
   - [x] any key that is not a digit or a move (`escape` included) cancels the pending number

version 0.0.8: internal refactoring
-----------------------------------

 - [x] refactor snapshot testing, so that each fake commit is tested individually
 - [x] move snapshot testing to `tests/`
 - [x] unit tests for the layout (blank rows between the header, the body, the files and the
   hunks), which was only covered by the snapshots

 - [x] Review the whole codebase style and readability
   - [x] `README.md` and `implementation_status.md`: typos and naming uniformization
   - [x] "chunk" renamed "hunk" in the code, `README.md` (with its definition) and
     `implementation_status.md`
   - [x] improve naming
   - [x] duplication and simplification
   - [x] iterators instead of loops, and `for` loops instead of iterators that only call `for_each`
     or `try_for_each`
   - [x] constants and comments of the arguments
   - [x] parameters and enums
   - [x] test data and test names
   - [x] comments

 - [x] extract gix-compat into a new library, `reedi-gix-compat` (a workspace member at the root of
   the repository, with the same version as `reedi`, licensed `MIT OR Apache-2.0` like `gix`)

 - [x] use a single `TAB_WIDTH` in the whole codebase

 - [x] every constant that will eventually become a setting should be defined in `settings.rs`

 - [x] extract diff machinery into a new library, `reediif` (a workspace member at the root of the
   repository, with the same version as `reedi`, licensed `GPL-3.0-or-later` like `reedi`)
   - `reediif`: diff computation, the pairing and the diff data model
   - `reedi`: settings and display (line number width, number of context lines)

version 0.0.9: real data
------------------------

 - [x] Display the same content as `$git log $base..HEAD -p --reverse`, where `$base` is:
   - during a rebase, the commit the commits are replayed onto (`onto`)
   - otherwise, if HEAD is attached to `$current_branch` and that has its upstream set, the
     upstream (possibly a local branch)
   - otherwise (no upstream, or HEAD detached), `refs/remotes/$remote/HEAD`, where `$remote` is
     the default remote (the only remote, otherwise `origin`)
   Details:
   - the commits are loaded by the library, before entering the alternate screen, so that its
     errors are displayed like the other errors (`reedi: $message`)
   - not in a repository, or no `$base`: exit with a clear error message (`reedi: branch $branch
     has no upstream and there is no $remote/HEAD`, `reedi: HEAD is detached and there is no
     $remote/HEAD`, or `default remote` instead of `$remote/HEAD` if there is none)
   - upstream not in the repository: exit with `reedi: the upstream $upstream of branch $branch
     was never fetched`
   - HEAD on a branch without commits: exit with `reedi: no commits on $branch`
   - empty range: exit with
     - `reedi: no unpushed commits on $branch` (upstream with the same branch name, its remote
       excluded)
     - `reedi: no commits on $branch that are not on $upstream` (upstream with another name)
     - `reedi: no commits on $branch that are not on $remote/HEAD` (no upstream)
     - `reedi: no commits on HEAD that are not on $remote/HEAD` (HEAD detached)
     - `reedi: no commits replayed yet onto $short_hash` (during a rebase)
   - renames are detected like git (`diff.renames`)
   - binary files are found from the attributes of the repository (`.gitattributes`,
     `.git/info/attributes`, `core.attributesFile`), then from their content like the fake data
   - symlinks are diffed as text, like git; mode-only changes and submodule changes are not
     displayed
   - merge commits have no diff, like `git log -p`
   - decorations: `HEAD`, local branches, remote branches and tags (other refs are ignored)
   - notes are not displayed
   - the short hash is the shortest unambiguous one, at least `core.abbrev` long
   - the subject and the body are those of `git log --pretty='%s'` and `--pretty='%b'`
   - in the metadata, the bytes that are not valid UTF-8 are replaced by `�`
 - [x] `fake::all()` is only used by the `--fake` option, whose help doesn't say it's the default
   anymore

 - [x] the data model uses `gix::ObjectId` instead of its own type for the hash of a commit

version 0.0.10: reviewing commit creation
-----------------------------------------

- [x] If the working directory is dirty, show the index, then the working directory, instead of the
  unpushed commits
  Details:
  - the working directory is dirty if a tracked file differs between HEAD and the index, or between
    the index and the working directory. Untracked files are neither counted nor displayed.
    Mode-only changes and submodule changes are not counted.
  - it is checked before `$base`: a dirty working directory is displayed even if there is no
    `$base`. On a branch without commits, the index is compared to an empty tree.
  - both are always displayed, even if one of them has no changes
  - the diffs are those of `git diff --cached` (index) and `git diff` (working directory), with the
    same rules as the commits (renames, binary files, symlinks), and the files are converted like
    `git diff` does (`core.autocrlf`, `text`/`eol` attributes, clean filters)
  - header: `index for $branch $subject` (`index $subject` if HEAD is detached, during a rebase
    `$branch` is the rebased branch) and `working directory`. `index for $branch`, `index` and
    `working directory` use the color of the hash. No other metadata is displayed.
  - `$subject` and the body of the index are the prepared commit message: the first existing file
    among `.git/MERGE_MSG`, `.git/SQUASH_MSG`, `.git/rebase-merge/message` and `commit.template`,
    without its comment lines (`core.commentChar`). Without one, the header has no subject.
  - status bar: `index for $branch: $subject` (`index: $subject` if HEAD is detached, without
    `: $subject` if there is no prepared message) and `working directory`. If there are unresolved
    conflicts: `working directory ($x conflicts left)`, with the parenthesis and its content in the
    error style, where `$x` is the number of `<<<<<<<` markers in the unmerged files (`1 conflict
    left` if there is only one). A marker that is already in HEAD is not a conflict.
  - unmerged files: in the index, the file name followed by ` (unmerged path)` (like binary
    files). In the working directory, the file on disk compared to its version in HEAD (ours).
  - a revision (but merge commits) without files displays `no changes` (dimmed) instead of the
    diff
  - data model: `Commit` gets its parents (`parent_ids`), to tell merge commits apart. The new
    types `Index` (branch, subject, body, files) and `WorkingDirectory` (files) only have their
    relevant fields.
  - fake data: the hidden option `--fake-dirty-directory` (conflicts with `--fake`) displays
    `etc/fake_commits/index` and `etc/fake_commits/working_directory`, ignored by `--fake`. Their
    files are like those of the other folders (`before`: HEAD/index, `after`: index/working
    directory). `index/metadata.toml` has `branch` (missing: HEAD is detached), `subject` and
    `body` (optional). `working_directory` has no `metadata.toml`: its unmerged files are those
    whose `after` adds a `<<<<<<<` marker (one of its files has a marker in both versions, which
    is not a conflict). They are unmerged in the index, and their `before` is the version in HEAD.
    `--fake-now` and `--fake-timezone` work with both options.
  - the `metadata.toml` of the fake commits has `parents` (a list of hashes): the parent of each
    fake commit is the previous one, the parent of the first one is not a fake commit

version 0.0.11: make it possible to change the before/after screen ratio
------------------------------------------------------------------------

- [x] Click-dragging the separation line should change the before/after screen ratio (50/50 at
  startup)
  Details:
  - the separation line is the column of the `│` starting the right half of a split row. Pressing
    the left button on it, on a split row displayed on the screen, starts dragging it. Elsewhere,
    pressing the button does nothing
  - while dragging, the separation line follows the mouse column, and the rows are rewrapped in
    the background, the rewrap being cancelled when the mouse column changes. Until a rewrap is
    finished, the previous rows are displayed at the new widths (cropped or padded). Releasing the
    button applies the ratio
  - during the drag, the cursor goes back on the character it was on when the drag started (see
    "When resizing" in the README)
  - when the terminal is resized, the rows are also rewrapped in the background, cancelled by a
    newer size, the previous rows being displayed meanwhile
  - the ratio is kept when the terminal is resized (the width of the left half is rounded down)
  - each half is at least as wide as the widest hunk of the displayed revisions needs (its line
    number column, its frame and its widest grapheme cluster), and at least 5 columns, so that
    changing the ratio never replaces a hunk by "This hunk cannot be displayed: the terminal is
    too narrow.". If the screen is too narrow for that, it is split 50/50
  - the mouse pointer has the `col-resize` shape over the separation line and while dragging it
    (`OSC 22`, ignored by the terminals that don't support it, like gnome-terminal), and its
    default shape otherwise, and when `reedi` exits, is suspended or panics
  - the mouse wheel scrolls the screen like `ctrl+e`/`ctrl+y`
  - a mouse click closes the error modal
  - the mouse events, but the moves, cancel the pending number
  - the ratio is not saved: it is 50/50 at each startup

version 0.0.12: improved display
--------------------------------

- [x] Fix `ctrl+e`/`ctrl+y`
- [x] Click set the cursor
- [x] Fix `j`/`k` and `down`/`up`
- [x] Fix `d`/`u` and `ctrl+d`/`ctrl+u`
- [x] Fix resizing

- [x] The name of a file should stay at the top of the screen until the last line of that file is
  scrolled away. When scrolling, if the filename didn’t fit in a single row, it is progressively
  shortened down to a single row using `…` instead of behing pushed away.
  Details:
  - with an actual scrolloff smaller than 2, the file name is shortened the same way down to a
    single row, then pushed above the screen
  - pressing the mouse button on the sticky header never starts dragging the separation line. The
    mouse wheel works as usual

- [x] The % (in number of rows) should be displayed on the right side of the status bar.
  Details:
  - it is also displayed while a number is pending, and not displayed if there are no rows

- [x] During rebase, the header says `index for git rebase --continue` instead of `index for
  $branch`

version 0.0.13: performance measurement
---------------------------------------

- [x] The dependencies are optimized in debug builds
- [x] A generated repository matching the performance target of the README (10 revisions of about
  1000 changed lines), whose diffs are shaped like real code, with several file types, mismatched
  removed/added lines counts, new, deleted, renamed and binary files. It is the same each time it
  is generated. It is guaranteed to contain:
  - a new, a deleted and a renamed file
  - moved blocks within a file, and between files, each with and without light edits
  - non-trivial moved blocks, whose lines change like in a real move (prefix removed, indentation
    changed), each with and without light edits, for example:
    - from an inline script of an HTML file to a dedicated JavaScript file
    - from a doc comment to a test file, in Rust and in Python
- [x] A hidden `--send-keys` option replays a sequence of keys written like in vim (`3jG<C-d>q`),
  and mouse events (`<LeftMouse:40,10>`), once the rows are displayed
- [x] Benchmarks of the startup (loading, wrapping and drawing the first frame), of the loading of
  the revisions, of the rewrap (80 and 200 columns) and of the drawing of a frame (80×24 and
  200×50), on the generated repository, with their allocations count
- [x] `.justfile` targets to generate the repository, benchmark, and profile the CPU (perf,
  Callgrind) and the memory (heaptrack)
- [x] `etc/profiling.md` explains how to measure the performance
- [x] The generator has an option to also leave uncommitted changes: `none` (default), `index`,
  `working-directory`, or `both`. Each of them is made like a revision (about 1000 changed lines,
  same mix of changes), and the working directory changes include an untracked file
- [x] A hidden `--timing <file>` option writes the time from start to the first full screen, and
  the duration of each refresh after a key, in milliseconds
- [x] The benches read the generated repository from a path given by an environment variable
- [x] `just measure [revision]` measures `revision` (default: the working tree):
  - `revision` is built with the `profiling` profile and frame pointers, in the target directory
    of `just perf` (so that the cargo cache is shared and the binaries can be profiled); a
    revision other than the working tree is built from `git archive` (with the `modalkit`
    submodule at its recorded commit), outside the working tree, so that nothing is stashed;
    each binary is kept, by source tree, so that it is built only once
  - on 2 generated repositories, generated by the working tree's generator, so that any measured
    revision runs on the same input: without uncommitted changes, and with both staged and
    unstaged changes
  - end-to-end, on 200×50 and 48×24 terminals, median of 5 runs, for "open, 1000 `j` (every key
    drawn, with a hidden `--draw-every-key` option), then `q`": instructions, CPU time, wall time, peak memory, time to the first full
    screen, longest refresh
  - the benches (startup, loading, rewrap, frame, with allocations counts), on the 2 repositories
  - each run is saved in `target/performance/<key>.json` with its identity, whose parts are kept
    separately: the source tree (the tree of the revision, or of the tracked files of the working
    tree), the repository (hashes of `HEAD`, of `@{upstream}`, of the index tree, of the working
    directory tree including the untracked files, and of `git config --list --local`), and the
    measurement script. `<key>` is the hash of that identity
- [x] `just compare [base]` displays the differences between the working tree and `base` (default:
  `HEAD`):
  - if the results of `base` are not saved yet, it asks `Build and measure <base>? [Y/n]` (and
    stops on `n`); the working tree is measured if its results are not saved yet
  - which parts of the identity differ between the two sides
  - a table per repository, terminal and scenario: base, working tree, difference in %
  - a warning for each measure that degrades by more than its threshold (instructions: 1 %; CPU
    time, wall time and peak memory: 5 %), and for each target of the README that is exceeded
    (500 MB, 1 s to open, 200 ms to the first full screen, 500 ms to refresh)
  - a nonzero exit status if a threshold or a target is broken
- [x] A versioned `commit-msg` hook (`etc/hooks/commit-msg`, installed by `just install-hooks`,
  which sets `core.hooksPath`) displays the comparison of a commit with its parent, and refuses
  the commit if it breaks a threshold or a target, unless its message has a `perf: <reason>`
  line. If the results of one side are not saved yet, it refuses the commit and says to run
  `just compare` first
- [x] `etc/profiling.md` explains `just measure`, `just compare` and the hook

version 0.0.14: line-diff, word-diff and syntax highlighting
------------------------------------------------------------

 - a file whose syntax highlighting fails has no syntax colors
 - on the cursor row, the background colors added by the following tasks (moved and move-copy
   lines, word-level diff) get a shade of their color, like those of the removed and added lines
 - styles are checked by unit tests, for the light and dark themes; snapshots stay text only, and
   the fake data is reviewed with `cargo run`

 - [x] Implement `f`/`F`

 - [x] Implement `ctrl+l`

 - [x] on the cursor row, each character with a background color (removed or added line) gets a
   shade of it (lighter in the dark theme, darker in the light one), and each character with the
   default background gets the cursor background; in the monochrome theme, only the characters that
   are not inverted are inverted

 - [x] add a visible `--color` option (default `auto`):
   - `never`: monochrome theme, no background detection
   - `auto`: monochrome theme if `NO_COLOR` is set and not empty, or `TERM` is `dumb` (or unset,
     except on Windows)
   - `always`: ignores `NO_COLOR` and `TERM`

 - [x] monochrome theme: `-`/`+` marker instead of the space after the `│ <line number> │` block

 - [x] `ctrl+e`/`ctrl+y`, `d`/`u` and the mouse wheel move only the screen: the cursor stays on its
   row of the screen, even inside the scrolloff margins and when the screen cannot move

 - [x] `d`/`u` move the screen `max(1, rounddown((height - 2) / 2))` rows instead of
   `height / 2`, so that `dd`/`uu` display every row

 - [x] implement `pagedown`/`pageup` and `ctrl+f`/`ctrl+b`

 - [x] implement `H`/`M`/`L`

 - [x] add a hidden `--fake-small` option: a single small fake commit, to test the behavior when
   the screen is bigger than the number of rows

 - [x] if the terminal can't be set up, print an error (`reedi: no terminal available` without a
   terminal) and exit with a non-zero code, instead of panicking

 - [x] at startup, the first screen stays displayed while the rows of all the revisions are
   built, instead of being replaced by an empty screen

 - [x] `--timing` also writes the time from start to the first complete screen (the first screen
   fully displayed: its rows wrapped, with the syntax colors of the files whose grammar is built
   at startup), which `just measure` saves and `just compare` compares, with the README's
   "1 second max to open" as target, instead of the wall time of an `open` scenario that isn't
   measured

 - [x] `just compare` applies the 5 % threshold of the times, with their notes, to the times to the
   first full and complete screens and to the longest refresh

 - [x] `--timing` also writes the time from start until the whole content is parsed (the files of
   all the revisions whose grammar is built at startup), which `just measure` saves as
   `whole_content_parsed_ms`, with the 5 % threshold of the times

 - [x] the keys of `--send-keys` are pressed as soon as the first screen is drawn; quitting stops
   the work in the background at once

 - [x] a hidden `--send-keys-after-parse <keys>` option, used instead of `--send-keys`, replays its
   keys once the whole content is parsed and the rows of all the revisions are built

 - [x] `just measure` also runs, on both terminals:
   - `open`: opened, then `q` with `--send-keys`; its wall time has the README's 200 ms target
   - `half-page`: `d` until the last row is displayed, every key drawn, with
     `--send-keys-after-parse`; its longest refresh is the longest, over the refreshes, of the
     fastest of the 5 runs; the 500 ms target applies to it

 - [x] the `scroll` scenario replays its keys with `--send-keys-after-parse`

 - [x] remove `${number}g`/`${number}G`: a number before `g`/`G` is ignored

 - [x] each half of a split row is at least 20 columns wide, instead of the width the widest hunk
   needs: a hunk needing more shows "This hunk cannot be displayed" while its half is narrower

 - [x] keys act as soon as what their result depends on is loaded, with a result that can't be
   told apart (estimated percentage aside) from applying each of them once all the revisions are
   loaded (`--draw-every-key` applies and draws each of them); the revisions the waiting keys need
   are loaded first, then those nearest to the screen, alternately below and above it
 - [x] the events of `--send-keys` are sent from the start, instead of once the first screen is
   drawn
 - [x] the `open` scenario replays `jq` instead of `q`, so that a screen is drawn before quitting
 - [x] `--timing` writes the time until the first user action is applied (its result displayed),
   instead of the first usable screen; `just measure` replays each user action as the first one
   (each new user action is added) and saves the longest of these times, on each terminal, as
   `first_user_action_applied_ms`, with the 5 % threshold and the README's "1 second max to open"
   as target

 - [x] the rows of the revisions on and around the screen are built first, and the keys act at
   once; the other rows are built in the background, outward from the cursor, alternately above and
   below it (when opening, when rewrapping, and after `g`/`G`)
 - [x] until the rows of all the revisions are built, the percentage of the status bar is estimated
   from the lines, with a `~`
 - [x] `g`/`G` build the rows of the first/last revisions first
 - [x] `--timing` also writes the time to the first usable screen (all the revisions received, and
   the rows of those displayed on the screen built), which `just measure` saves as
   `first_usable_screen_ms`, with the 5 % threshold of the times and the README's "1 second max to
   open" as target, instead of the first complete screen (kept, without target)

 - [x] the syntax colors appear after the text: the first complete screen is the first one
   displaying the rows of all the revisions, wrapped, without waiting for the syntax colors;
   `--timing` also writes the time to the first colored screen (the first complete screen whose
   displayed revisions have their syntax colors), which `just measure` saves as
   `first_colored_screen_ms`, with the 5 % threshold of the times and no target

 - [x] fake data update (new commits, displayed first):
   - [x] a commit for syntax highlighting:
     - [x] a Rust, a C++, a Python and a Markdown file, a file with an unknown extension (plain
       text) and a `Makefile` (known file name without extension)
     - [x] in the C++ file, a multi-line comment (`/* … */`) with a very long text identical
       before and after, containing a change, with a hunk starting inside the comment
     - [x] in the C++ file, a `/*` line added above an unchanged line, so that this line is code
       on the left and comment on the right
     - [x] a script without extension, starting with a `#!` line
   - [x] a commit for moved lines:
     - [x] the lines `abcd` become `acbd`, with `b` modified inside
     - [x] the same, with `c` modified inside
     - [x] a block moved between two files where all lines are identical
     - [x] a block moved between two files where a single line is identical
     - [x] a duplicated block (one line on the left, two on the right), containing:
       - [x] a line where all three are identical
       - [x] a line where the two on the right are identical, but differ from the left one
       - [x] a line where the left one is identical to one of the right ones, but not the other
     - [x] a deduplicated block (two lines on the left, one on the right)
     - [x] non-trivial moved blocks, whose lines change like in a real move (prefix removed,
       indentation changed), each with and without light edits: from an inline script of an HTML
       file to a dedicated JavaScript file, and from a doc comment to a test file, in Rust and in
       Python
   - [x] a commit for word-level diff:
     - [x] a paired line with several changed words in each code file (Rust, C++ and Python)
     - [x] a reindented-only line
     - [x] a line where only inner spaces change
     - [x] a line where only an invisible character changes, whose text says so

 - [x] moved line detection
 - [x] duplicated moved lines
 - [x] add test that a block moved from one commit to another is not detected as moved

 - [x] word-level diff
 - [x] match expected colorscheme (to review after the implementation):
   - removed word: `#901011` (dark), `#ffc0c0` (light)
   - added word: `#006000` (dark), `#a0efa0` (light)
   - moved word: `#4545ab` (dark), `#c0c0ff` (light)
 - [x] the replacements of invisible characters keep their own style (their foreground color and
   modifiers, on the background of the emphasis)

 - [x] `reedi-highlight` (MPL-2.0): the syntax highlighting internals of helix extracted into a
   library, attributing helix's authors (an `AUTHORS` file and a notice in each derived file); its
   README says it is a fork of helix internals

 - [x] per language syntax highlighting (both versions of each file are parsed whole in the
   background, the revisions nearest to the screen first; only the lines of the hunks are
   highlighted, and the parsed versions are not kept)
 - [x] use only foreground color, not style, not background
 - [x] only the lines of the hunks have syntax highlighting (all lines included unmodified)
 - [x] the `monochrome` theme has no syntax colors
 - [x] language detected like helix (file name, then `#!` line)
 - [x] `syntax-theme` setting, then helix's `theme` (a single name only if its background brightness
   matches), then `monokai`/`github_light`
 - [x] visible `--grammar fetch`/`--grammar build`; `network` cargo feature (on by default),
   without it fetch prints how to fill the runtime directory by hand
 - [x] missing grammars of the files of the displayed revisions fetched and built in the background
   (`build-grammars`, default `true`)
 - [x] queries and themes built into the binary, written to the runtime directory, rewritten after
   an update
 - [x] warning dialog for a missing compiler and for lasting failures (`n`: never again, state
   file); unreachable network silent
 - [x] user themes and queries like helix

 - [x] move detection: tree-sitter gives the ignored prefixes (comment punctuation, `>>>`/`...` in
   strings); the hardcoded list is removed
 - [x] moved lines appear once the files of their revision are parsed (monochrome too); `-`/`+`
   until then
 - [x] a missing compiler is warned about at startup (`Grammars cannot be built: no C/C++ compiler`)

version 0.0.15: improved navigation
-----------------------------------

- [x] `+`/`-`/double click on a separation line above `index`, displayed if there are unpushed
  commits, show/hide them; the line is muted green
- [x] during a rebase, `+`/`-`/double click on a separation line after the last revision show/hide
  the todo list entries; the line is muted green. Entries naming a commit look like
  commits, with the action before the hash (none for `pick`); `reword` entries have no diff; the
  others show the action, their line and their comments. Status bar: `todo $x/$y: …`
- [x] `+`/`-`/double click on hunks: the side is the one of the hunk the cursor is closer to (in
  rows); `-` hides the lines between that edge and the cursor, at least `expand-context`, keeping
  `default-hunk-context` context lines
- [x] `+`/`-`/double click on file names; the name and rule of a hidden file are gray; `+` resets
  the context of its hunks
- [x] the gray of hidden content is a color setting
- [x] `f`/`F` also stops at commit boundaries

- [x] a spinner replaces the left space of the mode name while work runs in the background
- [x] statements (and the bodies of their blocks) are recognized in every language that has them
- [ ] word-level diff compares a paragraph or a statement split over several lines as a whole
- [ ] `--fake`: a commit whose message has a paragraph wrapped over several lines, rewrapping,
  each without and with a real change (`b` -> `B`, an added `,`):
  - a call's argument list and a method chain (Rust), a long condition (Python)
  - a markdown paragraph, a comment paragraph (`//` and `#`), a docstring, a paragraph of a file
    without grammar
  - not compared as a whole: a block header joined with its body, two statements joined on one
    line, two paragraphs joined across their blank line
- [ ] search: fuzzy/regex/fixed, prefixes, closing of unclosed parts, multi-line space,
  incremental without slowdown, match count, persistent history, pattern and match colors,
  search settings, the `search` performance scenario

version 0.0.x: merge and merge-conflict
---------------------------------------

Goal:
 - support octopus merges when displaying merge commit
 - display ancestors of a merge conflict

version 0.0.x: editable areas interactivity
-------------------------------------------

TODO: decide if the index, if it doesn’t have a commit message yet, should get a placeholder, so
that it can be prepared.

 - [ ] Review mode
   - [ ] `left`/`right`
   - [ ]  `tab`/`shift+tab` (supports number prefix)
   - [ ] the current editable area (or next if on a non-editable area) should be highlighted
     - [ ] $commit_subject
     - [ ] $author
     - [ ] $date
     - [ ] $commit_message_body
     - [ ] each hunk

version 0.0.x: minimal editing
------------------------------

 - [ ] status bar displays the current mode (`Review` and `Edit`)
 - [ ] line wrapping support when editing the right side
 - [ ] Review mode
   - [ ] `enter` enters edit mode (with the embedded editor) in the current (or next) editable area
     - [ ] $author
     - [ ] $date
     - [ ] $commit_message_body
     - [ ] each hunk
 - [ ] Embedded editor
   - [ ] With syntax highlighting
   - [ ] `ctrl+escape`, `alt+escape` and `escape,escape` should go back to review mode
     - [ ] with modifications
     - [ ] without modifications
   - [ ] Modification not applied (only stay in memory, visible, but never applied to the working
     directory or git)
   - [ ] vim integration (using 3rd party crate). Current mode ("editing/insert" or
     "editing/normal", …) is displayed in the status bar
   - [ ] fake line numbers are updated if lines are added/removed
   - [ ] adding a new line on the right adds a blank filler (without line number) on the left

version 0.0.x: editing (single commit)
--------------------------------------

Enable editing only in the last commit ("editable areas" of older commit are still unmodifiable)

 - [ ] Embedded editor
   - [ ] scrolling works if all the text in a single editable area doesn’t fit in a single screen
   - [ ] Applying modifications
     - [ ] modifications to an editable area are applied to the last commit (`git commit --amend`)
     - [ ] it should work even if the number of lines in the patch changes
     - [ ] diffs are updated in real time

version 0.0.x: editing (multiple commits)
-----------------------------------------

 - [ ] Embedded editor
   - [ ] Applying modifications
     - [ ] modifications to an editable area are applied to the proper commit
     - [ ] diffs of future commits are updated
     - [ ] merge conflicts are properly displayed

version 0.0.x: display more commits
-----------------------------------

 - [ ] if they are hidden (the default outside of "commit creation") make it possible to show the
   index and the working directory (even if there is no diff)
 - [ ] make it possible to show/hide author/mail/date in the metadata of the index. When it’s not the
   current author and "now" (like it can be during rebase) this is shown by default
 - [ ] `--fake`/`--fake-dirty-directory` uses the dataset of the other option to show unpushed
   commits/working directory changes

version 0.0.x: move mode
------------------------

 - [ ] implement move mode and the associated shortcuts

version 0.0.x: real data details
--------------------------------

 - [ ] decorations honour `log.decorate` and `log.excludeDecoration`
 - [ ] notes (`refs/notes/commits`) are displayed, like `git log`
 - [ ] merge commits display the changes that are in neither parent, like
   `git log -p --remerge-diff`
 - [ ] commit metadata is converted to UTF-8 using its `encoding` header, like git
 - [ ] the `�` that replace the bytes of the metadata that are not valid UTF-8 use the `error`
   style (not the `�` of the commit)
 - [ ] display mode-only changes and submodule changes (and they count as making the working
   directory dirty)

version 0.0.x: prepare for upstreaming
--------------------------------------

 - [ ] Validate that reedi_gix_compat is compliant with the git license and not a mere translation,
   since the licenses are incompatible.

 - [ ] Review the API of reediif

 - [ ] When `reedi-highlight` moves to its own repository to be published, import the history of
   its files from helix (filtered to those files, renamed to their new paths), with the `#<number>`
   references of the commit messages rewritten to `helix-editor/helix#<number>`

 - [ ] Review the coherence of the READMEs, ensure that it’s concise enough, and not full of
   implementation details

# Possible improvements:

 - use a tree-sitter diff algorithm (like mergiraf), with line-based fallback (too slow, or no
   grammar file)
 - make the diff algo configurable?
 - add indicator to non-linear history
 - with stdout redirected (e.g. to a file), currently reedi draws its screen into it, escape
   sequences included. It should output the non-interactive, no UI, monochrome version

