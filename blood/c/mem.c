// Loads for src/ts.blood, which reads tree-sitter's finished trees in place.
#include <stdint.h>

uint64_t rg_u64_at(uint64_t a) { return *(const uint64_t *)(uintptr_t)a; }
uint32_t rg_u32_at(uint64_t a) { return *(const uint32_t *)(uintptr_t)a; }
uint16_t rg_u16_at(uint64_t a) { return *(const uint16_t *)(uintptr_t)a; }
uint8_t rg_u8_at(uint64_t a) { return *(const uint8_t *)(uintptr_t)a; }
