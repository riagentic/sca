// Unpack ZPAQ blocks from stdin to stdout with the original libzpaq:
//   g++ -O2 unzpaq.cpp -lzpaq -o unzpaq        (Debian: libzpaq-dev)
#include <libzpaq.h>
#include <cstdio>
#include <cstdlib>

void libzpaq::error(const char* message) {
    fprintf(stderr, "unzpaq: %s\n", message);
    exit(1);
}

struct In : libzpaq::Reader {
    int get() { return getchar(); }
};

struct Out : libzpaq::Writer {
    void put(int c) { putchar(c); }
};

int main() {
    In in;
    Out out;
    libzpaq::decompress(&in, &out);
}
