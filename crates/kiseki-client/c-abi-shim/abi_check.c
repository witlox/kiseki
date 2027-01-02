/* Says how C sees what crosses the border. tests/c_abi_link.rs compiles it, links it with the
 * library and compares each line with what Rust has. */
#include "kiseki_client.h"

#include <stddef.h>
#include <stdio.h>

#define SIZE(type) printf(#type " %zu\n", sizeof(type))
#define AT(type, field) printf(#type "." #field " %zu\n", offsetof(type, field))
#define VALUE(name) printf(#name " %u\n", (unsigned)(name))

int main(void) {
    SIZE(KisekiStatus);
    VALUE(KISEKI_OK);
    VALUE(KISEKI_NOT_FOUND);
    VALUE(KISEKI_PERMISSION);
    VALUE(KISEKI_IO_ERROR);
    VALUE(KISEKI_INVALID_ARG);
    VALUE(KISEKI_NOT_CONNECTED);
    VALUE(KISEKI_TIMED_OUT);

    SIZE(KisekiOptions);
    AT(KisekiOptions, struct_size);
    AT(KisekiOptions, address);
    AT(KisekiOptions, ca_file);
    AT(KisekiOptions, cert_file);
    AT(KisekiOptions, key_file);
    AT(KisekiOptions, token_file);
    AT(KisekiOptions, bucket);
    AT(KisekiOptions, connections);
    AT(KisekiOptions, cache_dir);
    AT(KisekiOptions, cache_mode);
    AT(KisekiOptions, cache_max_bytes);
    AT(KisekiOptions, cache_pool_id);

    SIZE(KisekiStat);
    AT(KisekiStat, struct_size);
    AT(KisekiStat, size);
    AT(KisekiStat, id);
    AT(KisekiStat, version);
    AT(KisekiStat, modified_sec);
    AT(KisekiStat, modified_nsec);
    AT(KisekiStat, kind);
    AT(KisekiStat, mode);
    AT(KisekiStat, links);

    SIZE(KisekiCacheStats);
    AT(KisekiCacheStats, l1_hits);
    AT(KisekiCacheStats, l2_hits);
    AT(KisekiCacheStats, misses);
    AT(KisekiCacheStats, bypasses);
    AT(KisekiCacheStats, errors);
    AT(KisekiCacheStats, l1_bytes);
    AT(KisekiCacheStats, l2_bytes);
    AT(KisekiCacheStats, meta_hits);
    AT(KisekiCacheStats, meta_misses);
    AT(KisekiCacheStats, wipes);
    return 0;
}
