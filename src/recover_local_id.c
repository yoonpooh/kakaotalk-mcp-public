#include <CommonCrypto/CommonDigest.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Recover only the numeric account ID matching the supplied local revision hash. */
static unsigned char target[64];
static atomic_uint_fast64_t cursor = 0, answer = UINT64_MAX;
static uint64_t limit;

static void *scan(void *unused) {
    (void)unused;
    unsigned char digest[64];
    char digits[24];
    while (atomic_load(&answer) == UINT64_MAX) {
        uint64_t start = atomic_fetch_add(&cursor, 100000);
        if (start >= limit) break;
        uint64_t end = start + 100000 < limit ? start + 100000 : limit;
        for (uint64_t n = start; n < end; n++) {
            int len = snprintf(digits, sizeof(digits), "%llu", (unsigned long long)n);
            CC_SHA512(digits, (CC_LONG)len, digest);
            if (memcmp(digest, target, 64) == 0) {
                atomic_store(&answer, n);
                return NULL;
            }
        }
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc != 2 || fread(target, 1, 64, stdin) != 64) return 2;
    char *tail;
    limit = strtoull(argv[1], &tail, 10);
    if (*tail || limit == 0 || limit > 6000000000ULL) return 2;
    pthread_t threads[4];
    int started = 0;
    for (; started < 4; started++)
        if (pthread_create(&threads[started], NULL, scan, NULL) != 0) break;
    if (!started) return 3;
    for (int i = 0; i < started; i++) pthread_join(threads[i], NULL);
    uint64_t found = atomic_load(&answer);
    if (found == UINT64_MAX) return 1;
    printf("%llu\n", (unsigned long long)found);
    return 0;
}
