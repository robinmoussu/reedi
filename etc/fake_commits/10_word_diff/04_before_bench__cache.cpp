#include <cstddef>
#include <cstdio>

// Word-level diff: capacity only gains the spaces that realign "=", which are the only part
// emphasized; time_to_live also changes its value.
struct Settings {
    std::size_t capacity     = 1024;
    std::size_t time_to_live = 60;
};

// Prints the settings of the cache.
int main() {
    Settings settings;
    // Word-level diff: several words of the format and of the arguments change.
    std::printf("capacity: %zu, time to live: %zu s\n", settings.capacity,
                settings.time_to_live);
}
