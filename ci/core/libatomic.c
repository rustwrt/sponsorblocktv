// SPDX-License-Identifier: GPL-3.0-or-later
/* Generic __atomic fallback for 32-bit arches without 64-bit atomics
 * (mips32, fa526, ppc32, i586...). Lock-based; compiler inlines the
 * lock-free sizes, these libcalls serve the wider ones. */
#include <pthread.h>
#include <stdint.h>
#include <string.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

#define ATOMIC_OPS(N, T)                                                     \
  T __atomic_load_##N(const volatile void *p, int mo) {                      \
    (void)mo; T v; pthread_mutex_lock(&lock);                                \
    memcpy(&v, (const void *)p, sizeof v);                                   \
    pthread_mutex_unlock(&lock); return v; }                                 \
  void __atomic_store_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; pthread_mutex_lock(&lock);                                     \
    memcpy((void *)p, &v, sizeof v);                                         \
    pthread_mutex_unlock(&lock); }                                           \
  T __atomic_exchange_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old);                                     \
    memcpy((void *)p, &v, sizeof v);                                         \
    pthread_mutex_unlock(&lock); return old; }                               \
  _Bool __atomic_compare_exchange_##N(volatile void *p, void *expected,       \
                                      T desired, _Bool weak, int s, int f) { \
    (void)weak; (void)s; (void)f; T cur;                                     \
    pthread_mutex_lock(&lock);                                               \
    memcpy(&cur, (void *)p, sizeof cur);                                     \
    _Bool ok = memcmp(&cur, expected, sizeof cur) == 0;                      \
    if (ok) memcpy((void *)p, &desired, sizeof desired);                     \
    else memcpy(expected, &cur, sizeof cur);                                 \
    pthread_mutex_unlock(&lock); return ok; }                                \
  T __atomic_fetch_add_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old + v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    pthread_mutex_unlock(&lock); return old; }                               \
  T __atomic_fetch_sub_##N(volatile void *p, T v, int mo) {                  \
    return __atomic_fetch_add_##N(p, (T)-v, mo); }                           \
  T __atomic_fetch_and_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old & v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    pthread_mutex_unlock(&lock); return old; }                               \
  T __atomic_fetch_or_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old | v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    pthread_mutex_unlock(&lock); return old; }                               \
  T __atomic_fetch_xor_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old ^ v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    pthread_mutex_unlock(&lock); return old; }                               \
  T __atomic_fetch_nand_##N(volatile void *p, T v, int mo) {                 \
    (void)mo; T old; pthread_mutex_lock(&lock);                              \
    memcpy(&old, (void *)p, sizeof old); T nv = ~(old & v);                  \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    pthread_mutex_unlock(&lock); return old; }

ATOMIC_OPS(1, uint8_t)
ATOMIC_OPS(2, uint16_t)
ATOMIC_OPS(4, uint32_t)
ATOMIC_OPS(8, uint64_t)

_Bool __atomic_is_lock_free(unsigned size, const volatile void *p) {
  (void)p;
  return size <= sizeof(void *);
}
void __atomic_thread_fence(int mo) { (void)mo; __sync_synchronize(); }
void __atomic_signal_fence(int mo) { (void)mo; }
