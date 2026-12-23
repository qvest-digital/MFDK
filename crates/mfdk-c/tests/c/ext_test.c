/* Devices and extensions declared from C: they reach the descriptor with
 * their backend and content flag, a table built against another ABI major
 * is refused, an unknown backend refuses the declaration, and the
 * registry calls refuse a NULL registry. */
#include <stdio.h>
#include <string.h>

#include <mfdk.h>

static int failures;

#define CHECK(cond)                                                         \
    do {                                                                    \
        if (!(cond)) {                                                      \
            fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #cond);      \
            failures++;                                                     \
        }                                                                   \
    } while (0)

/* What describe_json put in buf, NUL-terminated. */
static const char* text(mfdk_buf* buf) {
    static char s[1 << 16];
    size_t len = 0;
    const uint8_t* data = mfdk_buf_data(buf, &len);
    if (len >= sizeof s) len = sizeof s - 1;
    memcpy(s, data, len);
    s[len] = 0;
    return s;
}

static void stop(void* user) { (void)user; }

static const mfdk_ext_v1 EXT = {
    .struct_size = sizeof(mfdk_ext_v1), .name = "grade", .flags = MFDK_EXT_CONTENT_AFFECTING,
    .abi_major = MFDK_ABI_MAJOR, .abi_minor = MFDK_ABI_MINOR, .stop = stop,
};

static const mfdk_ext_v1 NEXT = {
    .struct_size = sizeof(mfdk_ext_v1), .name = "next", .abi_major = MFDK_ABI_MAJOR + 1,
};

static mfdk_backend backend = MFDK_BACKEND_ACCELERATOR;
static uint32_t memory_mib;
static uint64_t params_pool_max_bytes;
static mfdk_status next_status;

static mfdk_status describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "ext", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = MFDK_EXEC_SOFT_RT_PULL,
                                         .compute_us = 1000,
                                         .params_pool_max_bytes = params_pool_max_bytes});
    mfdk_d_device(d, &(mfdk_device_desc){.struct_size = sizeof(mfdk_device_desc),
                                         .resource = "example.com/gpu", .count = 2, .memory_mib = memory_mib,
                                         .backend = backend, .kind = "gpu", .arch = "sm_90"});
    next_status = mfdk_d_extension(d, &NEXT);
    mfdk_d_extension(d, &EXT);
    return mfdk_d_state(d, 1, NULL, 0, 0);
}

static mfdk_fn_result reduce(void* u, void* s, const mfdk_apply_ctx* c, uint32_t t, const void* a,
                             mfdk_buf* r) {
    (void)u, (void)s, (void)c, (void)t, (void)a, (void)r;
    return MFDK_FN_OK;
}

static mfdk_status derive(void* u, const void* s, const void* c, void* p) {
    (void)u, (void)s, (void)c, (void)p;
    return MFDK_OK;
}

static mfdk_outcome process(void* u, mfdk_tick* t, const void* p) MFDK_NONBLOCKING {
    (void)u, (void)t, (void)p;
    return MFDK_WRITE;
}

static const mfdk_function fn = {
    .struct_size = sizeof(mfdk_function),
    .describe = describe,
    .reduce = reduce,
    .derive = derive,
    .process = process,
};

static void* alloc(void* user, size_t len) {
    (void)user, (void)len;
    return NULL;
}

static void release(void* user, void* p, size_t len) { (void)user, (void)p, (void)len; }

int main(void) {
    mfdk_buf* buf = mfdk_buf_new();

    CHECK(mfdk_describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"devices\":[{\"backend\":{\"accelerator\":{\"arch\":\"sm_90\","
                            "\"kind\":\"gpu\"}},\"count\":2,"
                            "\"resource\":\"example.com/gpu\"}]") != NULL);
    CHECK(strstr(text(buf), "\"extensions\":[{\"contentAffecting\":true,\"name\":\"grade\"}]") !=
          NULL);
    CHECK(next_status == MFDK_ERR_ABI);

    backend = 9;
    CHECK(mfdk_describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "no backend 9") != NULL);
    backend = MFDK_BACKEND_ACCELERATOR;
    memory_mib = 512;
    CHECK(mfdk_describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "memory_mib is reserved") != NULL);
    memory_mib = 0;
    params_pool_max_bytes = 1 << 20;
    CHECK(mfdk_describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "params_pool_max_bytes is reserved") != NULL);

    CHECK(mfdk_reg_staging(NULL, alloc, release, NULL) == MFDK_ERR_ARG);

    mfdk_buf_free(buf);
    if (failures) fprintf(stderr, "%d failed\n", failures);
    return failures != 0;
}
