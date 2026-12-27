// Loads for src/ts.blood, which reads tree-sitter's finished trees in place.
#include <stdint.h>
#include <stdlib.h>
#ifdef __GLIBC__
#include <malloc.h>
#endif

uint64_t rg_u64_at(uint64_t a) { return *(const uint64_t *)(uintptr_t)a; }
uint32_t rg_u32_at(uint64_t a) { return *(const uint32_t *)(uintptr_t)a; }
uint16_t rg_u16_at(uint64_t a) { return *(const uint16_t *)(uintptr_t)a; }
uint8_t rg_u8_at(uint64_t a) { return *(const uint8_t *)(uintptr_t)a; }

// Gives freed memory back to the system, after indexing has used a lot of it.
void rg_trim(void) {
#ifdef __GLIBC__
  malloc_trim(0);
#endif
}
