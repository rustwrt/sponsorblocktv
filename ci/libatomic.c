// SPDX-License-Identifier: GPL-3.0-or-later
/* Generic __atomic fallback for 32-bit arches without 64-bit atomics
 * (mips32, fa526, ppc32, i586...). Lock-based; compiler inlines the
 * lock-free sizes, these libcalls serve the wider ones. */
#include <pthread.h>
#include <stdint.h>
#include <string.h>

#if defined(__arm__) && defined(__ARM_ARCH) && __ARM_ARCH < 6
/* ARMv4/v5 have no ldrex/strex; musl pthread mutex + futex path
 * recurses/overflows under qemu and old kernels. Use the kernel
 * kuser cmpxchg helper directly as a spinlock. */
static volatile int lock_word;
static void sbtv_lock(void) {
  typedef int (*kuser_cmpxchg_t)(int, int, volatile int *);
  kuser_cmpxchg_t cmpxchg = (kuser_cmpxchg_t)0xffff0fc0;
  while (cmpxchg(0, 1, &lock_word) != 0) { }
}
static void sbtv_unlock(void) {
  typedef void (*kuser_barrier_t)(void);
  ((kuser_barrier_t)0xffff0fa0)();
  lock_word = 0;
  ((kuser_barrier_t)0xffff0fa0)();
}
#else
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static void sbtv_lock(void) { pthread_mutex_lock(&lock); }
static void sbtv_unlock(void) { pthread_mutex_unlock(&lock); }
#endif

#define ATOMIC_OPS(N, T)                                                     \
  T __atomic_load_##N(const volatile void *p, int mo) {                      \
    (void)mo; T v; sbtv_lock();                                \
    memcpy(&v, (const void *)p, sizeof v);                                   \
    sbtv_unlock(); return v; }                                 \
  void __atomic_store_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; sbtv_lock();                                     \
    memcpy((void *)p, &v, sizeof v);                                         \
    sbtv_unlock(); }                                           \
  T __atomic_exchange_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old);                                     \
    memcpy((void *)p, &v, sizeof v);                                         \
    sbtv_unlock(); return old; }                               \
  _Bool __atomic_compare_exchange_##N(volatile void *p, void *expected,       \
                                      T desired, _Bool weak, int s, int f) { \
    (void)weak; (void)s; (void)f; T cur;                                     \
    sbtv_lock();                                               \
    memcpy(&cur, (void *)p, sizeof cur);                                     \
    _Bool ok = memcmp(&cur, expected, sizeof cur) == 0;                      \
    if (ok) memcpy((void *)p, &desired, sizeof desired);                     \
    else memcpy(expected, &cur, sizeof cur);                                 \
    sbtv_unlock(); return ok; }                                \
  T __atomic_fetch_add_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old + v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    sbtv_unlock(); return old; }                               \
  T __atomic_fetch_sub_##N(volatile void *p, T v, int mo) {                  \
    return __atomic_fetch_add_##N(p, (T)-v, mo); }                           \
  T __atomic_fetch_and_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old & v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    sbtv_unlock(); return old; }                               \
  T __atomic_fetch_or_##N(volatile void *p, T v, int mo) {                   \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old | v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    sbtv_unlock(); return old; }                               \
  T __atomic_fetch_xor_##N(volatile void *p, T v, int mo) {                  \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old); T nv = old ^ v;                     \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    sbtv_unlock(); return old; }                               \
  T __atomic_fetch_nand_##N(volatile void *p, T v, int mo) {                 \
    (void)mo; T old; sbtv_lock();                              \
    memcpy(&old, (void *)p, sizeof old); T nv = ~(old & v);                  \
    memcpy((void *)p, &nv, sizeof nv);                                       \
    sbtv_unlock(); return old; }

ATOMIC_OPS(1, uint8_t)
ATOMIC_OPS(2, uint16_t)
ATOMIC_OPS(4, uint32_t)
ATOMIC_OPS(8, uint64_t)


/* Generic-size __atomic and legacy __sync entry points. asm labels
 * avoid clang "definition of builtin" errors. */
#define GENERIC(name) static void *sbtv_##name
_Bool sbtv_atomic_is_lock_free(unsigned size, const volatile void *p)
    __asm__("__atomic_is_lock_free");
_Bool sbtv_atomic_is_lock_free(unsigned size, const volatile void *p) {
  (void)p; return size <= sizeof(void *);
}
void sbtv_atomic_load(unsigned size, const volatile void *src, void *dst,
                      int mo) __asm__("__atomic_load");
void sbtv_atomic_load(unsigned size, const volatile void *src, void *dst,
                      int mo) {
  (void)mo; sbtv_lock();
  memcpy(dst, (const void *)src, size); sbtv_unlock();
}
void sbtv_atomic_store(unsigned size, volatile void *dst, void *src, int mo)
    __asm__("__atomic_store");
void sbtv_atomic_store(unsigned size, volatile void *dst, void *src, int mo) {
  (void)mo; sbtv_lock();
  memcpy((void *)dst, src, size); sbtv_unlock();
}
void sbtv_atomic_exchange(unsigned size, volatile void *p, void *val,
                          void *old, int mo) __asm__("__atomic_exchange");
void sbtv_atomic_exchange(unsigned size, volatile void *p, void *val,
                          void *old, int mo) {
  (void)mo; sbtv_lock();
  memcpy(old, (void *)p, size); memcpy((void *)p, val, size);
  sbtv_unlock();
}
_Bool sbtv_atomic_compare_exchange(unsigned size, volatile void *p,
                                   void *expected, void *desired, _Bool weak,
                                   int s, int f)
    __asm__("__atomic_compare_exchange");
_Bool sbtv_atomic_compare_exchange(unsigned size, volatile void *p,
                                   void *expected, void *desired, _Bool weak,
                                   int s, int f) {
  (void)weak; (void)s; (void)f;
  sbtv_lock();
  _Bool ok = memcmp((void *)p, expected, size) == 0;
  if (ok) memcpy((void *)p, desired, size);
  else memcpy(expected, (void *)p, size);
  sbtv_unlock(); return ok;
}

#define SYNC_OPS(N, T)                                                       \
  T sbtv_sync_fetch_add_##N(volatile void *p, T v)                           \
      __asm__("__sync_fetch_and_add_" #N);                                   \
  T sbtv_sync_fetch_add_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_add_##N(p, v, 5); }                                \
  T sbtv_sync_fetch_sub_##N(volatile void *p, T v)                           \
      __asm__("__sync_fetch_and_sub_" #N);                                   \
  T sbtv_sync_fetch_sub_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_sub_##N(p, v, 5); }                                \
  T sbtv_sync_fetch_and_##N(volatile void *p, T v)                           \
      __asm__("__sync_fetch_and_and_" #N);                                   \
  T sbtv_sync_fetch_and_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_and_##N(p, v, 5); }                                \
  T sbtv_sync_fetch_or_##N(volatile void *p, T v)                            \
      __asm__("__sync_fetch_and_or_" #N);                                    \
  T sbtv_sync_fetch_or_##N(volatile void *p, T v) {                          \
    return __atomic_fetch_or_##N(p, v, 5); }                                 \
  T sbtv_sync_fetch_xor_##N(volatile void *p, T v)                           \
      __asm__("__sync_fetch_and_xor_" #N);                                   \
  T sbtv_sync_fetch_xor_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_xor_##N(p, v, 5); }                                \
  T sbtv_sync_fetch_nand_##N(volatile void *p, T v)                          \
      __asm__("__sync_fetch_and_nand_" #N);                                  \
  T sbtv_sync_fetch_nand_##N(volatile void *p, T v) {                        \
    return __atomic_fetch_nand_##N(p, v, 5); }                               \
  T sbtv_sync_add_fetch_##N(volatile void *p, T v)                           \
      __asm__("__sync_add_and_fetch_" #N);                                   \
  T sbtv_sync_add_fetch_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_add_##N(p, v, 5) + v; }                            \
  T sbtv_sync_sub_fetch_##N(volatile void *p, T v)                           \
      __asm__("__sync_sub_and_fetch_" #N);                                   \
  T sbtv_sync_sub_fetch_##N(volatile void *p, T v) {                         \
    return __atomic_fetch_sub_##N(p, v, 5) - v; }                            \
  T sbtv_sync_val_cas_##N(volatile void *p, T expected, T desired)           \
      __asm__("__sync_val_compare_and_swap_" #N);                            \
  T sbtv_sync_val_cas_##N(volatile void *p, T expected, T desired) {         \
    __atomic_compare_exchange_##N(p, &expected, desired, 0, 5, 5);           \
    return expected; }                                                       \
  _Bool sbtv_sync_bool_cas_##N(volatile void *p, T expected, T desired)      \
      __asm__("__sync_bool_compare_and_swap_" #N);                           \
  _Bool sbtv_sync_bool_cas_##N(volatile void *p, T expected, T desired) {    \
    return __atomic_compare_exchange_##N(p, &expected, desired, 0, 5, 5); }  \
  T sbtv_sync_lock_test_set_##N(volatile void *p, T v)                       \
      __asm__("__sync_lock_test_and_set_" #N);                               \
  T sbtv_sync_lock_test_set_##N(volatile void *p, T v) {                     \
    return __atomic_exchange_##N(p, v, 5); }                                 \
  void sbtv_sync_lock_release_##N(volatile void *p)                          \
      __asm__("__sync_lock_release_" #N);                                    \
  void sbtv_sync_lock_release_##N(volatile void *p) {                        \
    __atomic_store_##N(p, 0, 5); }

SYNC_OPS(1, uint8_t)
SYNC_OPS(2, uint16_t)
SYNC_OPS(4, uint32_t)
SYNC_OPS(8, uint64_t)

void sbtv_sync_synchronize(void) __asm__("__sync_synchronize");
void sbtv_sync_synchronize(void) {
  sbtv_lock();
  sbtv_unlock();
}
