#include <cstddef>
#include <cstdio>

// Word-level diff: capacity only gains the spaces that realign "=", which are the only part
// emphasized; time_to_live also changes its value.
struct Settings {
    std::size_t capacity          = 1024;
    std::size_t time_to_live      = 30;
    std::size_t disk_time_to_live = 3600;
};

// Prints the settings of both ca​ches (pasted with a zero-width space in "caches").
int main() {
    Settings settings;
    // Word-level diff: several words of the format and of the arguments change.
    std::printf("capacity: %zu, time to live: %zu s in memory and %zu s on disk\n",
                settings.capacity, settings.time_to_live, settings.disk_time_to_live);
}
