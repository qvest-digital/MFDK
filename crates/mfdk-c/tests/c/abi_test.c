/* The rules of mfdk.h, checked from C: struct growth, the ABI check,
 * refusals with their reason, one runtime per process, and a stop
 * requested before run. */
#include <signal.h>
#include <stdio.h>
#include <string.h>

#include "tcgen.h"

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

/* describe_json, printing a refusal's reason. */
static mfdk_status describe_json(const mfdk_function* fn, mfdk_buf* buf) {
    mfdk_status st = mfdk_describe_json(fn, buf);
    if (st != MFDK_OK) fprintf(stderr, "describe_json: %d: %s\n", st, text(buf));
    return st;
}

typedef struct {
    uint32_t a;
    uint64_t b;
} two;

/* mfdk_field as a header with only its first five members declared it. */
typedef struct {
    uint32_t struct_size;
    mfdk_type type;
    const char* name;
    size_t offset;
    const char* default_json;
} short_field;

static const short_field short_fields[] = {
    {sizeof(short_field), MFDK_T_U32, "a", offsetof(two, a), NULL},
    {sizeof(short_field), MFDK_T_IDX, "b", offsetof(two, b), "7"},
};

static const mfdk_field bad_type[] = {
    {.struct_size = sizeof(mfdk_field), .type = 99, .name = "a", .offset = 0},
};

static int variant;
static mfdk_port OUT;

/* A video output as a caller built against minor 1 declares it: its
 * struct ends at 104 bytes, and the bytes from 100 on are not its own. */
static mfdk_status minor1_video(mfdk_describer* d) {
    union {
        mfdk_output_desc o;
        unsigned char b[sizeof(mfdk_output_desc)];
    } u;
    memset(u.b, 0xff, sizeof u.b);
    mfdk_output_desc o = {.struct_size = 104, .kind = MFDK_KIND_VIDEO, .name = "out",
                          .domain = "d", .format = "video/v210", .width = 1920, .height = 1080};
    memcpy(u.b, &o, 100);
    return mfdk_d_output(d, &u.o, &OUT);
}

static mfdk_status describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "abi", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .compute_us = 100,
                                         .exec = variant == 3 ? MFDK_EXEC_CONTROL : 0});
    switch (variant) {
    case 0: /* short tables */
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 1: /* no state */
        return MFDK_OK;
    case 2: /* a type the header does not have */
        mfdk_d_parameters(d, bad_type, 1, sizeof(two));
        return mfdk_d_state(d, 1, NULL, 0, 0);
    case 6: /* a name the runtime's own series and events take */
        mfdk_d_function(d, "replica", 1);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 4: /* an output struct of minor 1 */
        minor1_video(d);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 11: /* a constant fill */
        mfdk_d_output(d,
                      &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                          .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                          .format = "video/smpte291", .fill = MFDK_FILL_CONSTANT},
                      &OUT);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 5: /* a signal state past the state's bound */
        mfdk_d_signal_state(d, (1u << 20) + 1);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 3: /* a control domain */
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 7: /* a domain written ahead */
        mfdk_d_domain_ahead_ms(d, "d", 40);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 12: /* a UI directory under the default policy, and under its own */
    case 13:
        mfdk_d_ui(d, "/srv/ui", variant == 12 ? NULL : "default-src 'none'");
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 8: /* ahead of a domain never declared */
        mfdk_d_domain_ahead_ms(d, "other", 40);
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 9: /* IS-12 workers, in declaration order */
        mfdk_d_nmos(d, MFDK_NMOS_IS04 | MFDK_NMOS_IS12);
        mfdk_d_nmos_worker(d, "keyer");
        mfdk_d_nmos_worker(d, "fader");
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    case 10: /* a worker without IS-12 */
        mfdk_d_nmos(d, MFDK_NMOS_IS04);
        mfdk_d_nmos_worker(d, "keyer");
        return mfdk_d_state(d, 1, (const mfdk_field*)short_fields, 2, sizeof(two));
    }
    return MFDK_ERR_ARG;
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

static mfdk_status constant(void* u, mfdk_port port, bool output, const void* config,
                            mfdk_buf* content) {
    (void)u, (void)port, (void)output, (void)config;
    return mfdk_buf_set(content, "", 1);
}

static const mfdk_function fn = {
    .struct_size = sizeof(mfdk_function),
    .describe = describe,
    .reduce = reduce,
    .derive = derive,
    .process = process,
};

int main(void) {
    mfdk_buf* buf = mfdk_buf_new();

    /* A struct is written as far as its struct_size reaches. */
    mfdk_version v;
    memset(&v, 0xab, sizeof v);
    v.struct_size = offsetof(mfdk_version, abi_minor);
    CHECK(mfdk_get_version(&v) == MFDK_OK);
    CHECK(v.abi_major == MFDK_ABI_MAJOR);
    CHECK(v.abi_minor == 0xabababab);
    v.struct_size = sizeof v;
    CHECK(mfdk_get_version(&v) == MFDK_OK);
    CHECK(v.abi_minor == MFDK_ABI_MINOR && v.version != NULL);
    CHECK(mfdk_get_version(NULL) == MFDK_ERR_ARG);

    CHECK(mfdk_buf_set(buf, "xy", 2) == MFDK_OK);
    CHECK(strcmp(text(buf), "xy") == 0);
    CHECK(mfdk_buf_set(NULL, "xy", 2) == MFDK_ERR_ARG);

    /* No runtime has read a secret; the buffer is left alone. */
    uint8_t value[4] = {7, 7, 7, 7};
    size_t len = 99;
    CHECK(mfdk_secret("license", "key", value, sizeof value, &len) == MFDK_MISSING);
    CHECK(value[0] == 7 && len == 99);
    CHECK(mfdk_secret(NULL, "key", value, sizeof value, &len) == MFDK_ERR_ARG);
    CHECK(mfdk_secret("license", "key", NULL, sizeof value, &len) == MFDK_ERR_ARG);
    CHECK(mfdk_secret("license", "key", value, sizeof value, NULL) == MFDK_ERR_ARG);

    /* Field tables of an older, shorter mfdk_field. */
    variant = 0;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "{\"a\":{\"default\":0,\"u32\":{}},\"b\":{\"default\":7,\"idx\":{}}}") != NULL);

    /* A constant fill needs the callback that gives its content; a table
     * that ends before it has none. */
    variant = 11;
    mfdk_function filled = fn;
    filled.constant = constant;
    CHECK(describe_json(&filled, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"fill\":\"constant\"") != NULL);
    filled.struct_size = offsetof(mfdk_function, constant);
    CHECK(describe_json(&filled, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "output out fills with MFDK_FILL_CONSTANT") != NULL);

    /* A refused declaration says why. */
    variant = 1;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "mfdk_d_state") != NULL);
    variant = 2;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "/parameters/a: no type 99") != NULL);

    variant = 6;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "replica: the runtime's own series") != NULL);

    /* A struct is read as far as its struct_size: bytes past it are not
     * members added later. */
    variant = 4;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "1920") != NULL);

    variant = 7;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"ahead\":{\"maxMs\":40}") != NULL);
    variant = 8;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "no domain other") != NULL);
    variant = 9;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"workers\":[\"keyer\",\"fader\"]") != NULL);
    variant = 10;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "a worker is declared while IS-04 or IS-12 is off") != NULL);

    variant = 12;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"ui\":{\"bundle\":\"dir\",\"dir\":\"/srv/ui\"}") != NULL);
    variant = 13;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(strstr(text(buf), "\"csp\":\"default-src 'none'\"") != NULL);

    variant = 5;
    CHECK(describe_json(&fn, buf) == MFDK_ERR_DESCRIBE);
    CHECK(strstr(text(buf), "larger than the state's bound of 1048576") != NULL);

    /* Another ABI is refused. */
    mfdk_runtime_config config = {
        .struct_size = sizeof config,
        .abi_major = MFDK_ABI_MAJOR + 1,
        .abi_minor = 0,
        .function = &tcgen,
    };
    mfdk_runtime* rt = NULL;
    CHECK(mfdk_runtime_create(&config, &rt) == MFDK_ERR_ABI);
    config.abi_major = MFDK_ABI_MAJOR;
    config.abi_minor = MFDK_ABI_MINOR + 1;
    CHECK(mfdk_runtime_create(&config, &rt) == MFDK_ERR_ABI);
    config.abi_minor = 11; /* mfdk_command_desc had another layout */
    CHECK(mfdk_runtime_create(&config, &rt) == MFDK_ERR_ABI);
    CHECK(mfdk_runtime_create(NULL, &rt) == MFDK_ERR_ARG);

    /* A control domain runs in no runtime call, so it is not declared. */
    variant = 3;
    config.abi_minor = MFDK_ABI_MINOR;
    config.function = &fn;
    CHECK(describe_json(&fn, buf) == MFDK_OK);
    CHECK(mfdk_runtime_create(&config, &rt) == MFDK_ERR_DESCRIBE && rt == NULL);
    config.function = &tcgen;

    /* One runtime per process, and describe_json waits for it. */
    config.abi_minor = MFDK_ABI_MINOR;
    CHECK(mfdk_runtime_create(&config, &rt) == MFDK_OK && rt != NULL);
    /* A peer's closed connection does not end the process. */
    struct sigaction on_pipe;
    CHECK(sigaction(SIGPIPE, NULL, &on_pipe) == 0 && on_pipe.sa_handler == SIG_IGN);
    mfdk_runtime* second = NULL;
    CHECK(mfdk_runtime_create(&config, &second) == MFDK_ERR_STATE);
    CHECK(describe_json(&tcgen, buf) == MFDK_ERR_STATE);

    /* mfdk_runtime_run runs hard-rt only: tcgen's soft-rt pull domain is
     * refused before anything runs, and the runtime can still run. */
    int32_t code = -1;
    CHECK(mfdk_runtime_run(rt, &code) == MFDK_ERR_STATE && code == -1);

    /* A stop requested before run stays pending for it. */
    CHECK(mfdk_runtime_request_stop(rt) == MFDK_OK);
    sigset_t pending;
    sigpending(&pending);
    CHECK(sigismember(&pending, SIGTERM) == 1);

    mfdk_runtime_destroy(rt);
    CHECK(describe_json(&tcgen, buf) == MFDK_OK);

    mfdk_buf_free(buf);
    return failures != 0;
}
