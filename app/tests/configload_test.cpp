#include "../src/teslaclient.h"
#include <QGuiApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <cassert>

extern "C" {
// The generated header itself (helper/build.rs): the test's entry points
// below must keep its signatures, or the test does not compile.
#include "electriceelcore.h"

static bool acceptRequests = false;
static QJsonObject submitted;
bool runtime_submit(Runtime *, const char *json) {
    submitted = QJsonDocument::fromJson(json).object();
    return acceptRequests;
}
void runtime_observe(Runtime *, void (*)(void *, const char *), void *) {}
bool fleet_is_redirect(const char *, const char *) { return false; }
}

int main(int argc, char **argv)
{
    qputenv("QT_QPA_PLATFORM", "minimal");
    QGuiApplication app(argc, argv);
    TeslaClient client(nullptr);
    int loaded = 0;
    int failures = 0;
    QObject::connect(&client, &TeslaClient::configLoaded, [&] { ++loaded; });
    QObject::connect(&client, &TeslaClient::configLoadError, [&](const QString &message) {
        assert(!message.isEmpty());
        ++failures;
    });
    client.refreshConfig();
    assert(loaded == 0);
    assert(failures == 1);
    // A rejected read publishes the error without fabricating configuration.
    assert(!client.configError().isEmpty());
    assert(!client.configReady());

    int exports = 0;
    QObject::connect(&client, &TeslaClient::automagicExportFinished,
                     [&](bool ok, const QString &path, const QString &message) {
        assert(!ok);
        assert(path.isEmpty());
        assert(!message.isEmpty());
        assert(!client.automagicExportBusy());
        ++exports;
    });
    client.exportAutomagicFlows();
    assert(exports == 1); // Rejected admission must stop the UI busy state.

    acceptRequests = true;
    client.setConfig("", "", "phone", 20, 5, "flash-lights", "honk");
    assert(submitted.value("op").toString() == "set_config");
    assert(submitted.value("cover_left_action").toString() == "flash-lights");
    assert(submitted.value("cover_right_action").toString() == "honk");
    client.setNotificationSettings(true, {"lock", "honk"});
    assert(submitted.value("op").toString() == "set_notification");
    assert(submitted.value("enabled").toBool());
    assert(submitted.value("actions").toArray() == QJsonArray({"lock", "honk"}));
    client.requestChangelog("c1", true);
    assert(submitted.value("op").toString() == "changelog");
    assert(submitted.value("request_id").toString() == "c1");
    assert(submitted.value("unseen").toBool());
    client.markChangelogSeen();
    assert(submitted.value("op").toString() == "changelog_seen");
    // Not sent: the page waiting for it hears so.
    QString failedChangelog;
    QObject::connect(&client, &TeslaClient::changelogFailed,
                     [&](const QString &id) { failedChangelog = id; });
    acceptRequests = false;
    client.requestChangelog("c2", false);
    assert(failedChangelog == "c2");
    // A forget not sent is said too: Settings has cleared its fields.
    QString forgottenService;
    bool forgottenOk = true;
    QObject::connect(&client, &TeslaClient::forgotten,
                     [&](const QString &service, bool ok, const QString &) {
                         forgottenService = service;
                         forgottenOk = ok;
                     });
    client.forgetFleet();
    assert(forgottenService == "fleet_api" && !forgottenOk);
    // A switch not sent: Settings puts it back.
    QString notSaved;
    QObject::connect(&client, &TeslaClient::settingNotSaved,
                     [&](const QString &setting, const QString &) { notSaved = setting; });
    client.setPhoneMaySleep(true);
    assert(notSaved == "set_phone_may_sleep");
    acceptRequests = true;

    QString leftAction, rightAction;
    QObject::connect(&client, &TeslaClient::configLoaded, [&] {
        leftAction = client.coverLeftAction();
        rightAction = client.coverRightAction();
    });
    int vehicleNameChanges = 0, notificationChanges = 0;
    QObject::connect(&client, &TeslaClient::vehicleNameChanged, [&] { ++vehicleNameChanges; });
    QObject::connect(&client, &TeslaClient::notificationSettingsChanged,
                     [&] { ++notificationChanges; });
    int sleepChanges = 0;
    QObject::connect(&client, &TeslaClient::phoneMaySleepChanged, [&] { ++sleepChanges; });
    assert(!client.phoneMaySleep());
    // Not saved by Rust: said the same way.
    notSaved.clear();
    const QByteArray refused = R"({"type":"setting_not_saved","setting":"set_update_check","error":"disk full"})";
    assert(QMetaObject::invokeMethod(&client, "deliverNotification", Qt::DirectConnection,
                                     Q_ARG(QByteArray, refused)));
    assert(notSaved == "set_update_check");
    const QByteArray notification = R"({"type":"config_loaded","cover_left_action":"flash-lights","cover_right_action":"honk","vehicle_name":"Eel","notification_enabled":true,"notification_actions":["honk","lock"],"phone_may_sleep":true})";
    const bool delivered = QMetaObject::invokeMethod(&client, "deliverNotification",
        Qt::DirectConnection, Q_ARG(QByteArray, notification));
    assert(delivered);
    assert(loaded == 1);
    assert(leftAction == "flash-lights");
    assert(rightAction == "honk");

    // Configuration properties: published from the reply, error cleared.
    assert(client.configReady());
    assert(client.configError().isEmpty());
    assert(client.coverLeftAction() == "flash-lights");
    assert(client.vehicleName() == "Eel" && vehicleNameChanges == 1);
    assert(client.notificationEnabled() && notificationChanges == 1);
    assert(client.notificationActions() == QStringList({"honk", "lock"}));
    assert(client.phoneMaySleep() && sleepChanges == 1);

    int vinChanges = 0, keyChanges = 0, pemChanges = 0;
    QObject::connect(&client, &TeslaClient::vinChanged, [&] { ++vinChanges; });
    QObject::connect(&client, &TeslaClient::hasKeyChanged, [&] { ++keyChanges; });
    QObject::connect(&client, &TeslaClient::publicKeyPemChanged, [&] { ++pemChanges; });
    auto deliver = [&](const QByteArray &json) {
        const bool ok = QMetaObject::invokeMethod(&client, "deliverNotification",
            Qt::DirectConnection, Q_ARG(QByteArray, json));
        assert(ok);
    };
    const QByteArray paired = R"({"type":"config_loaded","vin":"5YJ3E1EA0PF000000","has_key":true,"pem":"PEM","point":"04ab"})";
    deliver(paired);
    assert(client.vin() == "5YJ3E1EA0PF000000");
    assert(client.hasKey());
    assert(client.publicKeyPem() == "PEM");
    assert(client.publicKeyHex() == "04ab");
    assert(vinChanges == 1 && keyChanges == 1 && pemChanges == 1);
    // An identical configuration reply changes no property, so bound pages
    // (e.g. the dashboard's status refresh) do not react to it.
    deliver(paired);
    assert(vinChanges == 1 && keyChanges == 1 && pemChanges == 1);
    assert(loaded == 3); // configLoaded itself still reports every reply.

    // A deleted key must not leave a stale PEM on display.
    deliver(R"({"type":"config_loaded","vin":"5YJ3E1EA0PF000000","has_key":false,"pem":"PEM"})");
    assert(!client.hasKey());
    assert(client.publicKeyPem().isEmpty());
    assert(client.publicKeyHex().isEmpty());
    assert(vinChanges == 1);

    // A later failed reload keeps the last good values.
    acceptRequests = false;
    client.refreshConfig();
    assert(client.configReady());
    assert(client.vin() == "5YJ3E1EA0PF000000");
    assert(!client.configError().isEmpty());

    // Two pages' same command in the same millisecond: each its own ID,
    // with its prefix and car.
    const QString first = client.newRequestId("navigation", "VIN");
    const QString second = client.newRequestId("navigation", "VIN");
    assert(first != second);
    assert(first.startsWith("navigation#") && first.endsWith(":VIN"));

    // A pairing refused as another runs (its page opened again) does not
    // end the one under way: each has its own ID, which its answer carries.
    acceptRequests = true;
    const QString pairing = client.newRequestId("pairing:pair", "VIN");
    client.pair(pairing);
    assert(submitted.value("request_id").toString() == pairing);
    assert(client.actionRunning());
    const QString again = client.newRequestId("pairing:pair", "VIN");
    client.pair(again);
    QString answered;
    QObject::connect(&client, &TeslaClient::paired,
                     [&](const QString &requestId, bool, const QString &, const QString &) {
                         answered = requestId;
                     });
    deliver(QJsonDocument(QJsonObject{{"type", "paired"}, {"request_id", again}, {"ok", false},
                                      {"error", "busy"}}).toJson(QJsonDocument::Compact));
    assert(answered == again);
    assert(client.actionRunning());
    deliver(QJsonDocument(QJsonObject{{"type", "paired"}, {"request_id", pairing}, {"ok", true}})
                .toJson(QJsonDocument::Compact));
    assert(!client.actionRunning());

    // Only a key Rust says is unusable is one to replace.
    bool unusable = false;
    QObject::connect(&client, &TeslaClient::keyGenerated,
                     [&](const QString &, bool, const QString &, const QString &, bool said) {
                         unusable = said;
                     });
    const QString generation = client.newRequestId("pairing:generate_key", "VIN");
    client.generateKey(generation, false);
    deliver(QJsonDocument(QJsonObject{{"type", "key_generated"}, {"request_id", generation},
                                      {"ok", false}, {"unusable", true}})
                .toJson(QJsonDocument::Compact));
    assert(unusable);
    assert(!client.actionRunning());

    // A submit refused (queue full) answers at once, as its own request.
    acceptRequests = false;
    QString refusedKey;
    QObject::connect(&client, &TeslaClient::keyGenerated,
                     [&](const QString &requestId, bool, const QString &, const QString &, bool) {
                         refusedKey = requestId;
                     });
    const QString notSubmitted = client.newRequestId("pairing:generate_key", "VIN");
    client.generateKey(notSubmitted, true);
    assert(refusedKey == notSubmitted);
    assert(!client.actionRunning());
}
