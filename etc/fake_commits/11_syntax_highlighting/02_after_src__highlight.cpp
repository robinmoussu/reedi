#include <string>
#include <vector>

/*
 * This comment is longer than twice the context of a hunk, so the hunk
 * changing one of its words starts inside it, and the first lines of the
 * hunk are a part of the comment without its opening line. They are still
 * displayed in the color of the comments, on both sides, since each version
 * of the file is parsed from its first line.
 * The word changed on the next line is the only modification of the
 * comment: the parser reads the entire file, then this line is displayed.
 * The lines below the change are context lines, displayed in the color of
 * the comments too, up to the end of the hunk, which also stops inside the
 * comment, before its closing line, since the next modification is more
 * than twice the context below.
 * The closing line is not displayed in this hunk.
 */
struct Highlighter {
    std::vector<std::string> lines;
    std::size_t parsed = 0;
};

std::size_t parsed_lines(const Highlighter &highlighter) {
    return highlighter.parsed;
}

int line_count(const Highlighter &highlighter) {
    int count = static_cast<int>(highlighter.lines.size());
    // The next line is code on the left, and a comment on the right.
    /*
    int last_index = count - 1;
    */
    return count;
}
