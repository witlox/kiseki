// The C++ face of the library. tests/c_library.rs compiles and runs it.
#include "kiseki_client.h"

#include <cerrno>
#include <cstdio>
#include <cstring>

#define CHECK(what) do { if (!(what)) { printf("line %d: %s\n", __LINE__, #what); return 1; } } while (0)

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    const std::string dir = argv[2];
    const std::string ca = dir + "/ca", cert = dir + "/cert", key = dir + "/key", who = dir + "/alice";
    KisekiOptions options = KISEKI_OPTIONS_INIT;
    options.address = argv[1];
    options.ca_file = ca.c_str();
    options.cert_file = cert.c_str();
    options.key_file = key.c_str();
    options.token_file = who.c_str();
    options.bucket = "data";
    kiseki::Client client(options);
    client.mkdir("cpp");
    client.write("cpp/f", 0, "words", 5);
    kiseki::File file = client.open("cpp/f", KISEKI_READ | KISEKI_WRITE);
    file.write(5, "!", 1);
    char buf[9];
    CHECK(file.read(4, buf, sizeof buf) == 2 && !std::memcmp(buf, "s!", 2));
    CHECK(file.stat().size == 6);
    file.close();
    CHECK(client.read("cpp/f", 0, 99).size() == 6 && client.stat("cpp").kind == KISEKI_KIND_DIRECTORY);
    client.rename("cpp/f", "cpp/g");
    const auto names = client.list("cpp");
    CHECK(names.size() == 1 && names[0].first == "g" && names[0].second == KISEKI_KIND_FILE);
    try {
        client.read("cpp/f", 0, 1);
        CHECK(!"it is gone");
    } catch (const kiseki::Error &e) {
        CHECK(e.status == KISEKI_NOT_FOUND && e.error == ENOENT && std::strstr(e.what(), "cpp/f"));
    }
    client.unlink("cpp/g");
    client.rmdir("cpp");
    printf("done\n");
}
