// SPDX-License-Identifier: GPL-3.0-or-later
/* Unsigned CI-only isolation; never part of a Core release. */
#include <assert.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static int count;
static uint64_t wide;
static void *worker(void *unused) {
    (void)unused;
    for (int i = 0; i < 1000; i++) {
        assert(pthread_mutex_lock(&mutex) == 0);
        count++;
        assert(pthread_mutex_unlock(&mutex) == 0);
    }
    return NULL;
}
int main(int argc, char **argv) {
    assert(argc == 2);
    if (!strcmp(argv[1], "clock")) {
        struct timespec ts;
        assert(sizeof(time_t) == 8);
        assert(clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
        assert(ts.tv_nsec >= 0 && ts.tv_nsec < 1000000000L);
        printf("time_t=%zu timespec=%zu sec=%" PRId64 "\n",
               sizeof(time_t), sizeof(ts), (int64_t)ts.tv_sec);
    } else if (!strcmp(argv[1], "threads")) {
        pthread_t a, b;
        assert(pthread_create(&a, NULL, worker, NULL) == 0);
        assert(pthread_create(&b, NULL, worker, NULL) == 0);
        assert(pthread_join(a, NULL) == 0);
        assert(pthread_join(b, NULL) == 0);
        assert(count == 2000);
    } else if (!strcmp(argv[1], "atomic")) {
        uint64_t old = __atomic_fetch_add(&wide, UINT64_C(0x100000001), __ATOMIC_SEQ_CST);
        assert(old == 0);
        uint64_t expected = UINT64_C(0x100000001);
        assert(__atomic_compare_exchange_n(&wide, &expected, 7, 0,
                  __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST));
        assert(__atomic_load_n(&wide, __ATOMIC_SEQ_CST) == 7);
    } else return 2;
    puts("PASS");
    return 0;
}
