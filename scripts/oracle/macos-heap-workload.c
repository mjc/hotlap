#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static unsigned char *g_retained[8];
static unsigned char *g_reachable = NULL;

__attribute__((noinline)) static void pyroclast_touch(unsigned char *ptr, size_t len, int value) {
    memset(ptr, value, len);
    __asm__ volatile("" : : "r"(ptr) : "memory");
}

__attribute__((noinline)) static void pyroclast_heap_alloc_retained(void) {
    for (size_t i = 0; i < 8; ++i) {
        g_retained[i] = malloc(65536);
        if (!g_retained[i]) {
            perror("malloc retained");
            exit(2);
        }
        pyroclast_touch(g_retained[i], 65536, (int)(0x10 + i));
    }
    __asm__ volatile("" : : : "memory");
}

__attribute__((noinline)) static void pyroclast_heap_free_retained(void) {
    for (size_t i = 0; i < 8; ++i) {
        free(g_retained[i]);
        g_retained[i] = NULL;
    }
    __asm__ volatile("" : : : "memory");
}

__attribute__((noinline)) static void pyroclast_heap_reachable(void) {
    g_reachable = malloc(2048);
    if (!g_reachable) {
        perror("malloc reachable");
        exit(2);
    }
    pyroclast_touch(g_reachable, 2048, 0x22);
    __asm__ volatile("" : : : "memory");
}

__attribute__((noinline)) static uint64_t pyroclast_heap_transient(void) {
    uint64_t sum = 0;
    for (size_t i = 0; i < 64; ++i) {
        size_t len = 1024 + i * 16;
        unsigned char *ptr = malloc(len);
        if (!ptr) {
            perror("malloc transient");
            exit(2);
        }
        pyroclast_touch(ptr, len, (int)(i & 0xff));
        sum += ptr[0] + ptr[len - 1];
        free(ptr);
    }
    return sum;
}

__attribute__((noinline)) static uint64_t pyroclast_heap_nested(void) {
    unsigned char *outer = malloc(2048);
    if (!outer) {
        perror("malloc nested outer");
        exit(2);
    }
    pyroclast_touch(outer, 2048, 0x31);
    unsigned char *inner = malloc(3072);
    if (!inner) {
        perror("malloc nested inner");
        exit(2);
    }
    pyroclast_touch(inner, 3072, 0x32);
    uint64_t sum = outer[0] + inner[0];
    free(inner);
    free(outer);
    return sum;
}

__attribute__((noinline)) static uint64_t pyroclast_heap_interleaved(void) {
    unsigned char *first = malloc(4096);
    if (!first) {
        perror("malloc interleaved first");
        exit(2);
    }
    pyroclast_touch(first, 4096, 0x41);
    unsigned char *second = malloc(5120);
    if (!second) {
        perror("malloc interleaved second");
        exit(2);
    }
    pyroclast_touch(second, 5120, 0x42);
    uint64_t sum = first[0] + second[0];
    free(first);
    free(second);
    return sum;
}

__attribute__((noinline)) static uint64_t pyroclast_heap_reuse(void) {
    uint64_t sum = 0;
    for (size_t i = 0; i < 2; ++i) {
        unsigned char *ptr = malloc(768);
        if (!ptr) {
            perror("malloc reuse");
            exit(2);
        }
        pyroclast_touch(ptr, 768, (int)(0x50 + i));
        sum += ptr[0] + ptr[767];
        free(ptr);
    }
    return sum;
}

__attribute__((noinline)) static void pyroclast_heap_leaked(void) {
    unsigned char *ptr = malloc(4096);
    if (!ptr) {
        perror("malloc leaked");
        exit(2);
    }
    pyroclast_touch(ptr, 4096, 0x5a);
    ptr = NULL;
    __asm__ volatile("" : "+r"(ptr) : : "memory");
}

int main(void) {
    uint64_t checksum = 0;
    pyroclast_heap_alloc_retained();
    pyroclast_heap_reachable();
    checksum += pyroclast_heap_transient();
    checksum += pyroclast_heap_nested();
    checksum += pyroclast_heap_interleaved();
    checksum += pyroclast_heap_reuse();
    pyroclast_heap_free_retained();
    pyroclast_heap_leaked();
    printf("%" PRIu64 "\n", checksum);
    return 0;
}
