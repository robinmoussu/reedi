reedi
=====

`reedi` is a review editor

> Current implementation status is described in `implementation_status.md`

- It is a TUI tool to review unpushed revisions (diffs + their metadata). A revision is either a
  commit or the index / the working directory.
- Revisions are displayed in the order of `git log --reverse` (oldest first).
- The general interface is the same as `delta`, but commit messages, author, date and hunks are
  editable.
- All hunks have syntax and diff-aware coloration (including word-level diff)
- Inside a paragraph or a statement, changes of line breaks and indentation are ignored: the
  removed and added lines are compared as a whole, and only the tokens that really change are
  highlighted
- When saving all changes are applied, as-if an interactive rebase was done (note: maybe using `jj`
  instead of `git rebase` would lead to a better UX).
- In review mode the closest editable area is highlighted and the cursor visible (if the cursor is
  on an editable area, this one, otherwise the next one)
- In visual mode (selection) the current selection is highlighted
- If the terminal size changes, the UI is updated automatically
- If available, the kitty terminal protocol is used
- Like less, it uses the alternate screen
- Only supports utf-8, if data is invalid an error message describing the issue is shown
- Non-latin scripts are expected to be properly supported (best effort, I don’t read them,
  especially right-to-left scripts, but it’s a goal). For RTL scripts, it is expected that a
  terminal that supports bidirectional algorithm is used (like GNOME VTE or Konsole).
- Supports `.gitattributes`
- Binary files only show a message if they differ. Non-valid utf8 files are treated the same.
- Commit message, author name and other metadata are converted to utf8 using their `encoding`
  header, like git. The bytes that are still not valid utf8 are replaced by `�`, displayed with the
  error style.
- Read git configuration, and re-use its settings


Performance:
- should target for 10 revisions with 1000 lines diff (insertion + deletions) each as reported by
  `git log --stat`:
  - 500 MB max memory usage
  - 1 second max to open, ideally the first full screen drawn in less than 200ms
  - 200ms max to open and quit right away (`q`)
  - 500ms max to refresh the screen (including when scrolling or after complex actions), ideally
    less than 200ms

```
$hash $commit_subject $author $date ($tags, $branches)

$commit_message_body

$file
───────────────────────────────────────────────────────────────────────────────
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after

│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after

$file
───────────────────────────────────────────────────────────────────────────────
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after

───────────────────────────────────────────────────────────────────────────────
$hash $commit_subject $author $date ($tags, $branches)

$commit_message_body

$file
───────────────────────────────────────────────────────────────────────────────
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after

│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after
│ $line │ $before                       │ $line │ $after

───────────────────────────────────────────────────────────────────────────────
$status_line
```

For exact template and colors, inspiration should be taken from `delta` (except for hunk header `@@
-a,b +c,d @@` which is not shown).

Areas
-----

- `$hash` (short form) is non-editable
- `$commit_subject` is editable
- `$commit_message_body` is editable
- `$author` (author name) and `$date` (author date, using current git date format) are editable
- `$line` is non-editable and automatically updated both in the before (left) and after (right). The
  width of this field fits the largest number of that hunk.

- The general idea is to have a navigation mode, in which you can read the diffs, execute commands
  and navigate between the editable areas.
- Editable areas can either be modified using the embedded editor that can use vim (and ideally
  CUA (`ctrl+c`, `ctrl+z`, `ctrl+a`, …)/emacs/helix) style keybinding, or using an external editor
  (`$VISUAL`, or `EDITOR as fallback`).
- The diffs split the screen 50/50 at startup and can be changed by dragging the separation line.
  The ratio is kept if the terminal is resized
- The name of a file stays at the top of the screen until the last line of that file is scrolled
  away. If it doesn't fit, it is shortened with `…`
- A status bar displays the current mode and each mode has an accent color for the background of the
  name of the current mode (`Review`: blue, `Edit`: light green, `Search`: honey, `Comment`: dark
  green, `Command`: mango, `Selection`: purple, `Move`: dark red)
- After the mode, the status bar displays in gray:
    - while a number is pending: `The next command will be repeated <n> times`
    - commits: `commit $x/$y: $short_hash $summary` (`x`: index of the commit the cursor is on, `y`:
    number of commits displayed)
    - index and working directory: `index for $branch: $summary` (`index for git rebase --continue:
    $summary` during a rebase) and `working directory` (see "Commit creation")
- The right end of the status bar displays in gray the position of the cursor, in percent of the
  rows (`~42%` while it is still an estimate)
- In light mode, the background of the status bar (but the mode) is light gray
- While work runs in the background, a spinner replaces the left space of the mode name

Commit creation
===============

If the current working directory has uncommitted changes (either if there are changes in the index
or the working directory), then instead of displaying unpushed commits, `reedi` will display the
index, then the working directory (both are always displayed).

In the index and working directory revisions:
- The hash is replaced by `index for $branch` (`index` if HEAD is detached, `index for git rebase
  --continue` during a rebase) and `working directory` (same color)
- If there is a prepared commit message (like the one of a merge, or of `git cherry-pick
  --no-commit`), it’s displayed in the index
- Other metadata are not displayed
- Diffs are displayed normally (like `diff --cached` for the index and `diff` for the working
  directory). A revision without changes displays `no changes`.
- Unmerged files are displayed in the working directory, and the status bar displays the number of
  conflicts left

Expected implementation
=======================

The software is mainly a lib, with a slim binary which only reads the config and command line
options.

Interactivity
-------------

Saving and applying modifications:

- When starting `reedi` the current git state is saved
- Each time the `save` command is executed, this new state is saved
- It is always possible to undo all changes and restore the last saved state
- All modifications are immediately applied when leaving an editable area (but this state is not
  saved)
- When exiting `reedi`, if the saved state and the current git state don’t match, there is a
  confirmation dialog
- The default mode is the review mode

Cursor:

- When starting the application, the cursor is on the first row
- The cursor moves row by row: a line displayed on several rows (see "Line wrapping") counts as
  several rows
- The position of the cursor is made visible by highlighting the background of the current row
  (with a dim gray color)
- `$commit_subject`, `$author` and `$date` are on the same line. `right` and `left` is the only way
  to edit `$author` and `$date`, since the cursor is row-based. `right`/`left` can therefore select
  which of those 3 fields is active, and is highlighted when the cursor is on those lines. `j`/`k`
  do not stop on `$date` and `$author` (unless there is line wrapping) and reset to
  `$commit_subject` each time they leave and go back the line containing the subject.
- When resizing, the cursor screen position stays the same. The cursor goes on the row displaying
  the character that was the first of its row: the one of the right half of a diff if this half
  displayed text on that row, otherwise the one of the left half. For example if a line was
  displayed on one row and is now split in 2, the cursor stays on the first one, and if a line was
  displayed on 2 rows, now merged, and the cursor was on the second one, the merged row goes at the
  position of the cursor.
- When the cursor would move into (or further into) the `scrolloff` rows at the top/bottom of the
  screen, the screen moves instead (see `scrolloff` in Settings), unless the beginning/end of the
  file is reached.
- The screen stops moving up/down when the first/last row is displayed

Review mode:

- Invisible characters are displayed with a replacement character (trailing whitespace are always
  displayed, even if the line is wrapped)
- TODO: how is non-linear history displayed

- clicking on any row set the cursor position to this row

- `j`/`k` or `up`/`down` move the cursor one row.
- `tab`/`shift+tab` or `left`/`right` move the cursor to the next/previous editable area (this does
  include `commit_subject`, `author` and `date` that are on the same line)
- `g`/`G` move the cursor to first/last row
- `H`/`M`/`L` move the cursor to the first/middle/last row of the screen, outside the scrolloff
  margins unless the first/last row is displayed. The screen doesn't move
- `J`/`K` or `ctrl+down`/`ctrl+up` jump to the next/previous revision (and move the cursor row to
  the top of the screen)
- `f`/`F` jump to the next/previous file or revision (and move the cursor row to the top of the screen)
- `[`/`]` jumps to the next/previous merge conflict

- `ctrl+e`/`ctrl+y` or mouse wheel move the screen one row down/up
- `d`/`u` or `ctrl+d`/`ctrl+u` move the screen half a screen down/up
- `pagedown`/`pageup` or `ctrl+f`/`ctrl+b` move the screen a page down/up: like `dd`/`uu` (like
  `d`/`u` on a 1-row screen)
- `${count}d` then `${count}u`, or `${count}pagedown` then `${count}pageup` (or the opposite) go
  back to the starting position, unless the first/last row stops the screen
- moving page by page (`pagedown`/`pageup`, or `dd`/`uu`) always displays every row: none is
  hidden behind the sticky file name

- `+`/`-` on the line above `index` show/hide the unpushed commits
- during a rebase, `+`/`-` on the line after the last revision show/hide the commits left to rebase
- `-`/`+` on a file name hide/show its hunks
- `+`/`-` on a hunk show/hide `expand-context` lines of context above or below it
- a double click toggles what `+`/`-` show

- numbers before a move repeat that move by this amount
- `${number}H` or `${number}L` move the cursor to the `number`th row from the top/bottom of the
  screen, outside the scrolloff margins

- `enter` edit the current editable area (or the next one if on a line with only non-editable
  elements)
- `ctrl+enter` (or `alt+enter`) edit the current editable area (or next if on a non-editable area)
  with `$VISUAL` (or `$EDITOR` if unset)
- `c` enters comment mode / `C` with the external editor

- `/` starts search mode
- `?` starts search mode backward
- `n`/`p` (or `n`/`N`) jump to the next/previous match, `no more matches` after the last/first one
- A match the cursor jumps to is put in the middle of the screen, unless it is already displayed
- `/` or `?` then `enter` with an empty pattern shows the last results again
- While the cursor waits for a search result, `ctrl+c` cancels the search and the cursor stays
- `ctrl+l` (or `escape`) clears the screen and hides the match highlights and count; `n`/`p`
  show them again

- `ctrl+z` put the application in the background
- `q`/`ctrl+c` quit after a confirmation dialog if the currently saved state doesn’t match the
  current state
- `Q` undo all changes (after a confirmation dialog) and quit
- `w` or `ctrl+s` save the current git state (by default the state when opening `reedi`)
- `ctrl+r` undo all changes and restore the saved git state after a confirmation dialog

- `v` starts visual mode (available only on a hunk diff)
- maintaining `shift` and pressing `up`/`down` or `j`/`k` select those lines (like what the visual
  mode does), and when `shift` is released comment mode is opened on those lines. Same behavior
  with click+drag with the mouse

- `m` starts move mode (available only on a hunk diff). The moved span is all modified lines of the
  current hunk
- In visual mode, `m` starts move mode, and the span is the selected lines

- `b`/`e` adds lines at the beginning/end of the current hunk (possibly merging it with adjacent
  hunks)
- `space` toggle between expanding all hunks of the current file and restoring their default state

- `!` enters command mode

Selection (visual mode):

- selection can only be done in a single file, with a continuous range of lines. TODO: Until `b`/`e`
  are implemented, it is therefore limited to a single hunk. Once those will be implemented, trying
  to extend a range outside a hunk expand the hunk alongside the selection.
- `up`/`down` or `j`/`k` extend the selection in that direction
- `c`/`C` and `enter`/`ctrl+enter`(or `alt+enter`) enters comment mode with the embedded/external
  editor
- `escape` return to review mode. This also applies to `shift`-selection and drag-selection
- `o` switch to the other side of the selection (ie. next `up`/`down` will expand/shrink from the
  other side)

Comment mode:

- Comment mode open the embedded (or external) editor.
- Each comment is associated with a span. If comment mode was opened with `c`/`C` it is the whole
  highlighted area. If it was opened after a selection, the span is the span of the
  selection
- A non-empty comment creates a new editable area, clearing all its content removes it
- When exiting comment mode the comment file is updated. TODO: specify the format, but something
  like `file:begin-end\nindented multi-line comment` should work, more probably a `.typ` file
- When exiting `reedi` or saving, the human-readable comment file is updated. It should probably be
  a pdf generated with typst, that embeds the before/after state of the code + a few (3?) lines of
  context + the comment
- comments can also be sent to a MCP client (with a disabled-by-default cargo feature)

Search mode:

- It’s a one-line editable area in the status bar, colored by syntax (prefixes included), followed
  by any error; `?` precedes the pattern of a backward search
- Fuzzy by default: the characters in order, with gaps only inside a word (letters, digits, `_`);
  a space matches one or more other characters; `\` gives a character its regex meaning
- An initial `\R` forces regex (Perl syntax), `\F` fixed text, `\Z` fuzzy; `\I` ignores case,
  `\C` matches it, `\S` uses smartcase (default). They can be combined; `\\` starts with a `\`
- In fuzzy and fixed modes, a space also matches a line break inside a paragraph (comments and
  strings included) or a statement, but not between a block's header and its body
- In regex mode, a match can span the shown lines of one side: `\s` matches one or more
  whitespace characters, and after a line break also the indentation and comment marker of the
  next line; `\n` the same, but the whitespace must contain a line break
- Incremental: while typing, matches are highlighted and the cursor jumps to the next one (the
  previous one after `?`), without slowing typing down
- Only shown content is searched, without the replacements of invisible characters
- The status bar shows the match number and count before the percentage

- `enter` saves the pattern and returns to review mode
- `escape` (or `ctrl+c`) doesn’t save the pattern, and moves the cursor and the screen back to
  where they were before the search
- `up`/`down` or `ctrl+p`/`ctrl+n` restore the previous/next pattern, `alt+<`/`alt+>` the
  oldest/newest; the history is kept between sessions, and right after startup `n`/`N`/`p` use
  the last pattern of the previous session
- readline's editing keys
- `alt+e` opens the pattern in the external editor; newlines become spaces, as when pasting

Command mode:

- The interface is the same as the search mode
- `enter` will run `$command` at the current commit (as if `exec $command` had been used in
  `git rebase --interactive` after the current commit).
- The output of the command is displayed on the full screen, usual pager command (`j`/`k`,
  `ctrl+d`/`ctrl+e`,  …) should work and `q` or `enter` close it.
- If running that command modifies the working directory, the view is refreshed exactly as-if those
  modifications had been made using the editor (and the undo tree of the modified files is updated
  accordingly with a single new entry per area)

Edit mode (embedded editor):

- Invisible characters are displayed normally (no replacements character)
- Right-to-left text is reordered and joined by the terminal. The cursor moves in memory order, and
  is displayed on the character it is on
- Copy interacts with the system clipboard. In non-vim mode, `ctrl+c` copy
- Each editable area has a separate undo tree
- This undo tree is associated with the patch id of the associated revision, and thus re-loaded
  automatically between sessions
- `ctrl+escape` (or `alt+escape`, or `escape,escape` for old terminals) exit edit mode (reset to
  review mode)
- If the current editing mode is using vim-style keybinds, the vim mode is displayed in the status
  bar
- `author` and `date` are validated. During editing, if invalid, with a red background, when exiting
  edit mode, if still invalid, they are reset to the value before editing (e.g. multiline or invalid
  date format).
- When modified, `date` (if valid) is re-formatted using the current git date format preference
- When editing the `author` field `author <email>` should be used (with autocompletion for the list
  of recent authors), but only the author name is displayed. When entering edit mode, the author
  name is replaced by `author <email>`
- when entering edit mode, the cursor is put at the beginning of the line the cursor was in review
  mode. When exiting edit mode, the cursor stays on the same line.

Merge conflicts:

- Merge conflicts are displayed with the `<<</===/>>>` hunks, and are expected to be fixed
- A merge conflict indicator is displayed in the status bar
- `[`/`]` jumps to the next/previous merge conflict
- TODO: maybe using `jj` would help for merge conflicts

Move mode:

- `k`/`j` and `up`/`down` move the current span to the previous/next revision
- in move mode, all files/hunks are hidden, except for the current span and its surrounding context

Terminal protocol:
- Use kitty protocol by default, with a fallback for non-kitty-aware terminals
- A left-to-right mark (U+200E) is put after the first character of each row and after the last
  character of each column. Terminals reordering bidirectional text do it for the whole row, so
  without it, the punctuation and numbers next to a right-to-left text (like Persian) would be moved
  with it, even from another column

Line wrapping
-------------

The text area of a row is the columns of that row in which the text of a line is displayed. For the
header, the commit message and the file names, it is the whole row. In a diff, there is one text
area per half: the columns after its line number column, up to (excluding) the column reserved for
the `↵` marker.

A line too wide for its text area is displayed on several rows. A continuation row is a row
displaying the part of a line that did not fit on the previous row.

- Lines are broken at the break opportunities of the Unicode line breaking algorithm (UAX #14), as
  late as possible: for example at spaces and after a hyphen, but not between `.` and a letter. A
  word (the text between two break opportunities) wider than the text area is split after its last
  grapheme cluster that fits.
- Break opportunities are computed on the original text, not on the displayed text (in which the
  invisible characters are replaced). The replacement character of the last character before a
  break is displayed at the end of the row before the break if it fits.
- Widths are display widths: wide characters (like CJK and emoji) count for 2 columns. A wide
  character that does not fit at the end of a row goes to the next row, and the rest of the row
  is left blank.
- Whitespaces that break a line:
    - the spaces and U+2800 around a break are the ones ending the row before it and starting the
      row after it. If there is only one, it is not displayed (its column is left blank), unless it
      is a trailing space
    - otherwise, spaces before a break are displayed with the replacement character. Spaces that
      do not fit the row are moved to the next row (and are displayed as plain space like usual
      unless they are also trailing spaces)
    - U+2800 (braille pattern blank) can be part of the trailing whitespace, like spaces. When it is
      not, it is displayed with the replacement character when it is at the end or at the beginning
      of a row because of a wrap (unless it is the only space or U+2800 around that break), and
      displayed normally elsewhere
    - tabs that are the last character before the break, are displayed as `⇥` alone (without spaces
      up to the next tab stop). After a break they are displayed with the replacement character as
      usual (in all case `⇥` is displayed)
    - the replacement characters of non-trailing spaces, U+2800 and tabs use the dimmed whitespace
      color, and those of trailing spaces, U+2800 and tabs always use the highlighted whitespace
      color (including before a break)
    - other whitespaces are replaced and highlighted normally
- Tab stops are counted from the start of the text area
- Continuation rows start at the first column of the text area: the indentation of the line is not
  repeated.
- In a diff:
    - the last column of each half is always reserved for the `↵` marker, which is displayed on
      each row followed by a continuation row of the same line
    - continuation rows display the line number column without number (`│    │`, as wide as the
      line number column of the hunk)
    - if one side of a line wraps on more rows than the other, the shorter side is padded with rows
      displaying only the line number column without number
- The header and the commit message are wrapped the same way, but without `↵`
  marker. The header can be broken inside any field (like the subject, or between `tag:` and the
  tag name), each part keeping the color of its field. The spaces between the fields are never
  replaced (nor colored as dimmed or highlighted whitespace), even next to a break.
- File names are also wrapped without `↵` marker, but are broken between any two grapheme
  clusters. Their spaces and U+2800 ending or starting a row are always displayed with the
  replacement character, even alone, except those of the label, the arrow and the suffix.
- Right-to-left text is broken in memory order, like any other text, and then reordered by the
  terminal (see the beginning of this document). The right-to-left part of a text area can thus be
  displayed on either side of its left-to-right part. Rows are still left-aligned.
- A text area too narrow to display a grapheme cluster of its line (0 column, or 1 column for a wide
  character) cannot be wrapped. In a diff, a clear error message is displayed in place of the
  hunk. Elsewhere, or if this error message cannot be displayed either, `reedi` exits with a clear
  error message.

Settings
--------

- All settings can be configured in `$XDG_CONFIG_HOME/reedi/config.toml` (if unset:
  `~/.config/reedi/config.toml`)
- A missing file, or a file without the preference key, means the preference is unset
- An unreadable file, an invalid TOML file, or an invalid value makes `reedi` exit with a
  clear error message
- A warning is displayed if an unknown key is used (displaying both the faulty key and its value)

- There is a named action for each shortcut, and all of them can be remapped (and unmapped).
- `incremental-search`: true
- `scrolloff`: 5
    - The top `scrolloff` rows of the screen and the bottom `scrolloff` ones are inside the
    scrolloff margins
    - Moving the cursor into (or further into if it’s already inside) the scrolloff moves the
    screen instead
    - Moving the screen ignores the scrolloff
    - When the screen moves, the cursor stays on the same row of the screen, even inside the
    scrolloff margins
    - Setting the cursor position ignores the scrolloff
- external editor (by default `$VISUAL`, then `$EDITOR`) can be changed
- `search-case`: smartcase (default), ignorecase, noignorecase
- `search-pattern`: fuzzy (default), regex, fixed
- `search-result-direction`: `fixed` (default: `n` next, `p` previous) | `search-direction`
  (`n` goes in the direction of `/` or `?`)
- embedded editor style can be set to vim (default) / emacs / CUA / helix
- tab width is 4 spaces by default
- theme has light, dark, and monochrome variant (terminal theme by default, dark otherwise)
- `--color` (default `auto`):
    - `never`: monochrome theme
    - `auto`: monochrome theme if `NO_COLOR` is set and not empty, or `TERM` is `dumb` (or unset,
      except on Windows)
    - `always`: ignores `NO_COLOR` and `TERM`
- `syntax-theme`: a helix theme name, or `{ dark = "…", light = "…" }`. If unset: the `theme` of
  helix's `config.toml` (a single name is used only if its background matches the terminal's
  brightness), then `monokai` (dark) or `github_light` (light)
- `build-grammars` (default `true`): fetch and build the missing grammars in the background
- `--grammar fetch` / `--grammar build`: fetch or build the grammars of all languages, print the
  progress and errors, then exit
- The remembered answers of warnings are in `$XDG_STATE_HOME/reedi/state.toml` (if unset:
  `~/.local/state/reedi/state.toml`)
- each invisible character replacements can be configured. Default:
    - tab: `⇥`, followed by spaces up to the next tab stop
    - space, when trailing or before a wrapping break: `∙`
    - U+2800, braille pattern blank, when trailing or before or after a wrapping break: `∙`
    - U+2800, other position: no replacement
    - note: unless it is trailing, the only space or U+2800 around a wrapping break is not displayed
      (its column is left blank), whatever its replacement
    - non-ASCII spaces (U+00A0, U+1680, U+2000–U+200A, U+202F, U+205F, U+3000): `⍽`
    - control characters (U+0000–U+001F), except tab and line feed: their control picture, from `␀`
      to `␟` (U+2400 + their code)
    - carriage return: `␍`, only if a version of a file mixes line endings, or if the before and
      after versions of a file use different line endings
    - delete (U+007F): `␡`
    - line separators (U+2028, U+0085) and paragraph separator (U+2029): `␤`
    - bidirectional text controls (U+202A–U+202E, U+2066–U+2069, U+200E, U+200F, U+061C): `⇄`
    - zero-width characters (U+200B, U+200D, U+2060, U+FEFF), soft hyphen (U+00AD), U+180E, U+034F,
      variation selectors (U+FE00–U+FE0F, U+E0100–U+E01EF) and tag characters (U+E0000–U+E007F):
      `⌁`. The zero-width joiner (U+200D), variation selectors and tag characters are kept when they
      are inside a grapheme cluster (what is displayed as a single character) that starts with an
      emoji. The zero-width non-joiner (U+200C) is never replaced
    - any other invisible character (control characters U+0080–U+009F, Hangul fillers U+115F,
      U+1160, U+3164 and U+FFA0, and the other characters with the Unicode property
      `Default_Ignorable_Code_Point`): `⍰`
- color of each invisible character replacements category:
    - dimmed whitespace: dim gray
    - highlighted whitespace: bold red
    - all other invisible characters: bold red
- error color: bold bright red
- current mode accent color:
    - Review: blue
    - Edit: light green
    - Search: honey
    - Comment: dark green
    - Command: mango
    - Selection: purple
    - Move: dark red
- `default-hunk-context`: 3
- Themes are the same as `delta`’s default:
  - dark: `Monokai Extended`
  - light: `GitHub`
  - monochrome: black and white only
- maximum distance of a matching pair (from 0, identical, to 1, nothing in common):
  - displayed side by side: 0.6
  - moved (when not identical): 0.4
- embedded bidi support for RTL language on terminal that do not support it: auto (default), enable
  or disabled (using `unicode-bidi` + terminal detection for auto (and config suggestion for proper
  RTL support if auto is used and RTL languages are used))
- `expand-context`: 10
- `hidden-content-color`: gray
- `hidden-revisions-separator-color`: muted green

Diff model
----------

A hunk is a group of modified lines of a file, with the unchanged lines around them (the context),
like the `@@` sections of `git diff`. Changes separated by few enough unchanged lines are in the
same hunk.

All the diff machinery is available as a standalone internal library: `reediif`
- TODO: validate public interface (as long as this note is here, there is strictly ZERO backward
  compatibility promise, the goal is to refine the interface)

A hunk is a list of lines, each one being either unchanged, removed, added or moved, with the line
number of its first line in the before and after version of the file matching the color of the
background of that line.

Word-level diff:
- All words of a non-matching pair (so pure deletion, and pure addition) have word-level diff
  coloration, including their trailing whitespace but not their indentation
- Whitespace changes (indentation, spaces between words, a tab replaced by spaces) are word-level
  diffs too: only the added or removed whitespace is emphasized (an indentation going from 12 to
  8 spaces emphasizes 4 spaces)

Moved lines:
- leading and trailing whitespace, comment punctuation and doctest prefixes (found by tree-sitter)
  are ignored when computing move (but are still displayed as word-level diff)
- Moved lines appear once their revision is parsed
- Is a best effort, it is always possible that if a line is moved (with or without modifications
  inside the line itself), that the old line will be shown as removed and the new as added
- Moved lines are tracked across files within a single revision
- Inside a file, if the 4 lines "abcd" become "acbd":
  - either b or c will be the moved line and the other unmodified
  - if the inside of b is modified, and not c, then c will always be seen as unmodified and
    vice-versa
- Two lines are considered for move-detection only if either:
  - they are identical (ignoring leading and trailing whitespace)
  - both lines are in the same file
  - their respective closest non-blank lines above or below are either:
    - an exact match
    - also a moved line pair
  - they are in different files, share a word found in at most 8 added lines of the revision, and
    form a run of at least 2 such pairs whose lines follow each other on both sides
- An identical line found in more than 8 removed or 8 added lines of the revision (like `<tr>`)
  doesn't make its neighbors considered, but can still be matched through its own neighbors
  - said otherwise, if left side have lines "abcdefg", and right side "xBCdEFy", where B,C,E and F
    are lines with minor difference compared to b,c,e and f respectively, then d will be found by
    exact match, then C and E by being close enough and with an exact match neighbor, and finally B
    and F by being close enough with a moved-pair neighbor (cC and eE respectively).
- A block is a run of consecutive moved lines whose matches are also consecutive lines on the
  other side
- Such lines are always considered for move detection if they are in a block of at least 20
  alphanumeric characters (like git), counted on the left side; shorter blocks may or may not be
- A blank line between two lines of a moved block is moved with them if it is removed on the left
  and added on the right (with word-level diff if their whitespace differs); otherwise it is only
  removed or only added
- For a line L (on the left) matched with R (on the right) from another hunk:
  - the right side of L contains a copy of R, and the left side of R a copy of L, even if they are
    identical, with word diff, using the move-copy colorscheme
  - a copy displays the line number of its line in its own version of the file
  - above a copy, a row displays the path of its file (shortened like file names to fit), or
    `(this file)` for the current file, unless the copy continues the copy of the row above (same
    hunk, next line)
- A line matched with a line of its own hunk only has the moved colors: its other half is empty
  (no copy)

Duplicated moved lines:
- If moved lines have multiple valid matches (identical or close enough), this means that there is
  a duplication (or deduplication, or both)
- The copies of all the matches of a line are displayed right after it, in the order of the files
  of the revision
- Identical copies (same text, whitespace included) are merged into one row, placed where the
  first of them would be:
  - its path row displays the paths of the copies with their line numbers, or with their count if
    they don't fit
  - its number column displays the number of the copy that continues the rows around it
  - a merged row continues the row above (no path row) if it has the same files and every number
    is one higher
- On the original line, each word that differs from at least one of the lines of the set of the
  other side is a diff
- For each copy, only words that do not match the original are a diff
- Example: lines moved from `src/parser.rs` to three files, where the copies of line 10 differ in
  one of them, and the copies of lines 15 and 16 are at different line numbers:
  ```
  │    │                             │    │!src/gateway.rs: 3-4 / src/proxy.rs: 3-4 / src/server.rs: 3-4
  │  8 │>const COUNT: usize = 100;   │  3 │<const COUNT: usize = 100;
  │  9 │>const LENGTH: usize = 8192; │  4 │<const LENGTH: usize = 8192;
  │    │                             │    │!src/gateway.rs: 5 / src/server.rs: 5
  │ 10 │>const LINE: usize = 8192;   │  5 │<const LINE: usize = 8192;
  │    │                             │    │!src/proxy.rs
  │    │                             │  5 │<const LINE: usize = 16384;
  …
  │    │                             │    │!src/gateway.rs: 11-12 / src/proxy.rs: 10-11 / src/server.rs: 10-11
  │ 15 │>count: COUNT,               │ 11 │<count: COUNT,
  │ 16 │>length: LENGTH,             │ 12 │<length: LENGTH,
  ```
- Word-level diff, with `[…]` marking a diff:
  ```
  │    │                       │    │!src/b.rs
  │  5 │>[aaa] [bbb] ccc       │ 10 │<[AAA] bbb ccc
  │    │                       │    │!src/c.rs
  │    │                       │ 20 │<aaa [BBB] ccc
  ```
- Choice between matches:
  - every valid match is kept (as a duplication), so the result does not depend on the order in
    which lines are processed, except when only one pair can be displayed side by side:
    - several candidates in the same group of removed/added lines for the same line
    - crossing pairs (removed `p`, `q` and added `Q'`, `P'`)
  - in those cases, the most similar pair is displayed side by side (ties are broken from top to
    bottom on the left side), and the other one is displayed as moved
  - a match between lines that are not identical is dropped if both of its lines have a better
    (more similar) match, and a match only found through a run of similar lines of different files
    is dropped if one of its lines has one

Colorscheme
-----------

- The syntax colors come from a helix theme (setting `syntax-theme`)
- Matches use the theme's `ui.selection` color, the current match `ui.selection.primary`
  (monochrome: underline / reverse)
- The line between revisions is red (TODO: make it configurable, ideally re-use something from git
  colorscheme that would make sense)
- `$hash`, `$author`, `$date`, `$tags` and `$branches` use git coloration
- `$file` and the line just below share the same color (blue)
- The `↵` marker of wrapped lines has the same color as `$line` (blue)
- Replacement characters of invisible characters have 3 categories:
    - dimmed whitespace: non-trailing spaces before a line wrap, non-trailing U+2800 at the end or
      at the beginning of a row because of a line wrap (except the only space or U+2800 around a
      line wrap, which is not displayed), and non-trailing tabs (including before a line wrap)
    - highlighted whitespace: trailing whitespace (including U+2800, whitespace-only lines, and
      before a line wrap), and in a file name, the whitespace at both ends of each folder and of
      the file name (the parts of the path between the `/`)
    - all other invisible characters

Line-level diff:
- change the background color of the whole affected line (including leading and trailing
  whitespace)
- moves are blue, move-copy are italic + dim blue, deletion red, addition green
- monochrome:
  - no background
  - the space immediately after the `│ <line number> │` block is replaced by a marker, on every
    row of a wrapped line:
    - `-`: removed line
    - `+`: added line
    - `>`: moved line
    - `<`: move-copy line
    - `!`: path of the other file of a move across files

Word-level diff:
- light/dark themes use bold + another shade of the same background color
- moved words (in moved and move-copy lines) use another shade of blue
- the replacement characters of invisible characters keep their color and modifiers, on the
  background of the emphasis
- monochrome uses underline

Syntax highlighting:
- per language syntax highlighting, with the tree-sitter grammars, queries and themes of helix
- The language is detected like helix: from the file name (extension, name, pattern), or else from
  the interpreter of a `#!` first line. If nothing matches, the file is plain text (no
  highlighting).
- Each side is highlighted from its own version of the file; a move-copy line takes the colors of
  the copied line
- Only the lines of the hunks get syntax colors, and only as a foreground color; the monochrome
  theme has none
- The syntax colors may appear after the text
- A file whose highlighting fails has no syntax colors
- Grammars live in `$XDG_DATA_HOME/reedi/runtime` (if unset: `~/.local/share/reedi/runtime`), with
  the queries and themes reedi writes there (rewritten after an update of reedi)
- The missing grammars of the files of the displayed revisions are fetched and built in the
  background; their colors appear once they are built
- Building needs a C/C++ compiler. Without one, a warning is displayed at startup (`n`: never show it
  again), and the build is retried at each start
- An unreachable network is silent, retried at the next start. A refused fetch or a failed build is
  displayed once in the same warning, and retried only after an update of reedi or a `--grammar`
  command
- Without the `network` feature, reedi doesn't fetch: put the grammar sources in
  `<runtime>/grammars/sources` by hand, then run `reedi --grammar build`
- Like helix, user themes go in `~/.config/reedi/themes` and user queries in
  `~/.config/reedi/runtime/queries`; a user file replaces the built-in one of the same name

