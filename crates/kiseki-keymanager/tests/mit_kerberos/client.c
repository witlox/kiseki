/* The client's end of run.sh: a context of MIT Kerberos for the service in argv[1], one signed and
 * one sealed message each way. It writes tokens to fd 3 and reads answers from fd 4. */
#include <gssapi/gssapi_krb5.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static FILE *to, *from;

static void check(const char *what, OM_uint32 major, OM_uint32 minor) {
    if (!GSS_ERROR(major)) return;
    OM_uint32 ignored, more = 0;
    gss_buffer_desc text;
    gss_display_status(&ignored, minor, GSS_C_MECH_CODE, gss_mech_krb5, &more, &text);
    fprintf(stderr, "%s: %.*s\n", what, (int)text.length, (char *)text.value);
    exit(1);
}

static gss_buffer_desc ask(const char *what, gss_buffer_t token) {
    fprintf(to, "%s ", what);
    for (size_t i = 0; i < token->length; i++) fprintf(to, "%02x", ((unsigned char *)token->value)[i]);
    fprintf(to, "\n");
    fflush(to);
    static char line[1 << 17];
    if (!fgets(line, sizeof line, from)) { fprintf(stderr, "%s: no answer\n", what); exit(1); }
    size_t n = strcspn(line, "\n") / 2;
    unsigned char *bytes = malloc(n + 1);
    for (size_t i = 0; i < n; i++) sscanf(line + 2 * i, "%2hhx", &bytes[i]);
    return (gss_buffer_desc){n, bytes};
}

int main(int argc, char **argv) {
    /* Without a third argument it wants nothing of the server, as rpc.gssd with a libtirpc of
     * today (`rpc_gss_seccreate` with an empty request). With one, mutual authentication. */
    OM_uint32 wants = argc > 2 ? GSS_C_MUTUAL_FLAG : 0;
    to = fdopen(3, "w");
    from = fdopen(4, "r");
    OM_uint32 minor, major;
    gss_name_t name;
    gss_buffer_desc service = {strlen(argv[1]), argv[1]}, token, answer, none = GSS_C_EMPTY_BUFFER;
    major = gss_import_name(&minor, &service, GSS_C_NT_HOSTBASED_SERVICE, &name);
    check("name", major, minor);
    gss_ctx_id_t context = GSS_C_NO_CONTEXT;
    major = gss_init_sec_context(&minor, GSS_C_NO_CREDENTIAL, &context, name, gss_mech_krb5,
                                 wants, 0, NULL, &none, NULL, &token, NULL, NULL);
    check("ticket", major, minor);
    answer = ask("ticket", &token);
    if (wants) {
        major = gss_init_sec_context(&minor, GSS_C_NO_CREDENTIAL, &context, name, gss_mech_krb5,
                                     wants, 0, NULL, &answer, NULL, &token, NULL, NULL);
        check("answer", major, minor);
    } else if (answer.length) {
        fprintf(stderr, "an answer that nobody asked for\n");
        return 1;
    }
    if (major != GSS_S_COMPLETE) { fprintf(stderr, "not complete\n"); return 1; }

    gss_buffer_desc call = {6, "a call"}, done = {4, "done"}, plain;
    check("sign", gss_get_mic(&minor, context, 0, &call, &token), minor);
    answer = ask("signed", &token);
    check("signature", gss_verify_mic(&minor, context, &done, &answer, NULL), minor);
    check("seal", gss_wrap(&minor, context, 1, 0, &call, NULL, &token), minor);
    answer = ask("sealed", &token);
    int sealed = 0;
    check("open", gss_unwrap(&minor, context, &answer, &plain, &sealed, NULL), minor);
    if (!sealed || plain.length != 14 || memcmp(plain.value, "a call is done", 14)) return 1;
    return 0;
}
