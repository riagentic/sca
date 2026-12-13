// Unpack ZPAQ blocks from stdin to stdout with the original libzpaq:
// with libzpaq.cpp and libzpaq.h from https://github.com/zpaq/zpaq:
//   g++ -O2 -Dunix -I. unzpaq.cpp libzpaq.cpp -pthread -o unzpaq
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
