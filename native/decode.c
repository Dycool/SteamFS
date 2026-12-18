#include <stdlib.h>
#include "LzmaDec.h"

static void *allocate(ISzAllocPtr allocator, size_t size)
{
    (void)allocator;
    return size <= 65536 ? malloc(size) : NULL;
}

static void release(ISzAllocPtr allocator, void *memory)
{
    (void)allocator;
    free(memory);
}

// Input starts with the five LZMA property bytes. Use the caller's exact
// output buffer as the dictionary. No allocation based on dictionary size.
__declspec(dllexport) int SteamFS_Decode(const Byte *input, int length, Byte *output, int capacity)
{
    static const ISzAlloc allocator = { allocate, release };
    if (!input || !output || length <= LZMA_PROPS_SIZE || capacity <= 0) return 0;
    SizeT available = length - LZMA_PROPS_SIZE;
    SizeT written = capacity;
    ELzmaStatus status;
    SRes result = LzmaDecode(output, &written, input + LZMA_PROPS_SIZE, &available,
        input, LZMA_PROPS_SIZE, LZMA_FINISH_END, &status, &allocator);
    return result == SZ_OK && written == (SizeT)capacity &&
        (status == LZMA_STATUS_FINISHED_WITH_MARK || status == LZMA_STATUS_MAYBE_FINISHED_WITHOUT_MARK);
}
