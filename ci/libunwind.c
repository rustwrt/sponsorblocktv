// SPDX-License-Identifier: GPL-3.0-or-later
/* Minimal _Unwind API for panic=abort static binaries: no exception
 * unwinding ever runs (panic aborts, unwind tables are stripped for
 * size); std only references these for best-effort backtraces, which
 * report an empty stack here. */
#include <stddef.h>
#include <stdlib.h>

typedef enum {
  _URC_NO_REASON = 0,
  _URC_FOREIGN_EXCEPTION_CAUGHT = 1,
  _URC_FATAL_PHASE2_ERROR = 2,
  _URC_FATAL_PHASE1_ERROR = 3,
  _URC_NORMAL_STOP = 4,
  _URC_END_OF_STACK = 5,
  _URC_HANDLER_FOUND = 6,
  _URC_INSTALL_CONTEXT = 7,
  _URC_CONTINUE_UNWIND = 8
} _Unwind_Reason_Code;

struct _Unwind_Exception;
struct _Unwind_Context;
typedef _Unwind_Reason_Code (*_Unwind_Trace_Fn)(struct _Unwind_Context *,
                                                void *);

_Unwind_Reason_Code _Unwind_Backtrace(_Unwind_Trace_Fn fn, void *arg) {
  (void)fn; (void)arg;
  return _URC_END_OF_STACK;
}
unsigned long _Unwind_GetIP(struct _Unwind_Context *ctx) {
  (void)ctx; return 0;
}
unsigned long _Unwind_GetIPInfo(struct _Unwind_Context *ctx, int *before) {
  (void)ctx; if (before) *before = 0; return 0;
}
unsigned long _Unwind_GetCFA(struct _Unwind_Context *ctx) {
  (void)ctx; return 0;
}
void *_Unwind_FindEnclosingFunction(void *pc) { (void)pc; return NULL; }
void *_Unwind_GetLanguageSpecificData(struct _Unwind_Context *ctx) {
  (void)ctx; return NULL;
}
unsigned long _Unwind_GetRegionStart(struct _Unwind_Context *ctx) {
  (void)ctx; return 0;
}
unsigned long _Unwind_GetTextRelBase(struct _Unwind_Context *ctx) {
  (void)ctx; return 0;
}
unsigned long _Unwind_GetDataRelBase(struct _Unwind_Context *ctx) {
  (void)ctx; return 0;
}
void _Unwind_SetGR(struct _Unwind_Context *ctx, int index,
                   unsigned long value) {
  (void)ctx; (void)index; (void)value;
}
void _Unwind_SetIP(struct _Unwind_Context *ctx, unsigned long value) {
  (void)ctx; (void)value;
}
_Unwind_Reason_Code _Unwind_RaiseException(struct _Unwind_Exception *exc) {
  (void)exc; abort();
}
void _Unwind_Resume(struct _Unwind_Exception *exc) { (void)exc; abort(); }
void _Unwind_DeleteException(struct _Unwind_Exception *exc) { (void)exc; }
_Unwind_Reason_Code _Unwind_ForcedUnwind(struct _Unwind_Exception *exc,
                                         void *stop, void *arg) {
  (void)exc; (void)stop; (void)arg; abort();
}
int __gcc_personality_v0(int version, int actions, unsigned long cls,
                         struct _Unwind_Exception *exc,
                         struct _Unwind_Context *ctx) {
  (void)version; (void)actions; (void)cls; (void)exc; (void)ctx;
  return _URC_CONTINUE_UNWIND;
}

/* ARM EABI unwind helpers referenced by std on arm targets. */
int _Unwind_VRS_Get(void *ctx, int regclass, unsigned regno, int repr,
                    void *value) {
  (void)ctx; (void)regclass; (void)regno; (void)repr; (void)value;
  return -1;
}
int _Unwind_VRS_Set(void *ctx, int regclass, unsigned regno, int repr,
                    void *value) {
  (void)ctx; (void)regclass; (void)regno; (void)repr; (void)value;
  return -1;
}
int _Unwind_VRS_Pop(void *ctx, int regclass, unsigned discriminator,
                    void *value) {
  (void)ctx; (void)regclass; (void)discriminator; (void)value;
  return -1;
}
