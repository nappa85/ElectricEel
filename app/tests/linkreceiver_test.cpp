// LinkReceiver (src/linkreceiver.h): which links it keeps, and how many.
// Any session process can call openUrl, so it filters what it queues.
#include "../src/linkreceiver.h"

#include <QCoreApplication>
#include <cstdio>
#include <cstdlib>

static int failures = 0;

static void check(bool ok, const char *what)
{
    if (!ok) {
        std::fprintf(stderr, "FAIL: %s\n", what);
        failures++;
    }
}

int main(int argc, char **argv)
{
    QCoreApplication app(argc, argv);
    LinkReceiver receiver;
    int received = 0;
    QObject::connect(&receiver, &LinkReceiver::linksReceived, [&received]() { received++; });

    receiver.openUrl({QStringLiteral("https://tesla.com/_ak/example.com"),
                      QStringLiteral("geo:45.5,9.2"),
                      QStringLiteral("HTTP://maps.google.com/?q=1,2"),
                      QStringLiteral("file:///etc/passwd"),
                      QStringLiteral("javascript:alert(1)"),
                      QStringLiteral("https://x.com/") + QString(5000, QLatin1Char('a'))});
    check(received == 1, "one signal for one call");
    const QStringList kept = receiver.takeLinks();
    check(kept == QStringList({QStringLiteral("https://tesla.com/_ak/example.com"),
                               QStringLiteral("geo:45.5,9.2"),
                               QStringLiteral("HTTP://maps.google.com/?q=1,2")}),
          "only http(s) and geo links, not too long, in order");
    check(receiver.takeLinks().isEmpty(), "taken links are gone");

    receiver.openUrl({QStringLiteral("file:///x")});
    check(received == 1, "no signal when nothing was kept");

    for (int i = 0; i < 20; i++)
        receiver.openUrl({QStringLiteral("https://maps.google.com/?q=%1,1").arg(i)});
    const QStringList newest = receiver.takeLinks();
    check(newest.size() == 8, "at most 8 waiting");
    check(newest.last() == QStringLiteral("https://maps.google.com/?q=19,1"), "the newest are kept");

    if (failures == 0)
        std::printf("linkreceiver_test: all passed\n");
    return failures == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}
