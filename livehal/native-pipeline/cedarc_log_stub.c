/* Allwinner liblog's log_printf is referenced by the prebuilt V861 cedar
 * static archives (libvenc_*.a, libVE.a, ...) but no liblog provider exists
 * in a fully static riscv64 musl link — provide the symbol here.
 * Compiled only in the cedar_mpp (V861/sun252iw1) static build. */
#include <stdarg.h>
#include <stdio.h>

void log_printf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
}
