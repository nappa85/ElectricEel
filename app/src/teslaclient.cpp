#include "teslaclient.h"

#include <QDebug>
#include <QGuiApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <QLocale>
#include <QStringList>
#include <QStandardPaths>
#include <QUuid>

extern "C" {
#include "electriceelcore.h"
}

TeslaClient::TeslaClient(Runtime *runtime, QObject *parent)
    : QObject(parent), m_runtime(runtime)
{
    runtime_observe(m_runtime, &TeslaClient::notification, this);
    connect(qApp, &QGuiApplication::applicationStateChanged,
            this, &TeslaClient::onApplicationStateChanged);
    onApplicationStateChanged(QGuiApplication::applicationState());
}

TeslaClient::~TeslaClient()
{
    // Rust guarantees no callback can use this QObject after detachment returns.
    // Qt discards queued deliveries automatically when the QObject is destroyed.
    runtime_observe(m_runtime, nullptr, nullptr);
}

QString TeslaClient::newRequestId(const QString &prefix, const QString &vin) const
{
    // Sailfish's Qt predates QUuid::WithoutBraces; trim the canonical braces.
    return prefix + QStringLiteral("#") + QUuid::createUuid().toString().mid(1, 36)
        + QStringLiteral(":") + vin;
}

void TeslaClient::notification(void *context, const char *json)
{
    auto *client = static_cast<TeslaClient *>(context);
    // Copy the borrowed data while the callback is live. All property changes
    // and signals must happen on Qt's GUI thread, never on Rust's worker.
    QMetaObject::invokeMethod(client, "deliverNotification", Qt::QueuedConnection,
                              Q_ARG(QByteArray, QByteArray(json)));
}

void TeslaClient::deliverNotification(const QByteArray &json)
{
    const QJsonObject event = QJsonDocument::fromJson(json).object();
    const QString type = event.value("type").toString();
    const QString id = event.value("request_id").toString();
    const QString error = event.value("error").toString();
    const bool ok = event.value("ok").toBool();
    if (type == "initialized") {
        // Snapshot acknowledgement; phone-key state follows separately.
    } else if (type == "core_stopped") {
        // A panic, or a task of the core that ended before its time: the app
        // quits, and Rust shuts down as at any quit (the crash log and the
        // system notification say so).
        qWarning() << "TeslaClient: the core stopped:" << event.value("reason").toString();
        QCoreApplication::exit(1);
    } else if (type == "phone_key_state") {
        const bool active = event.value("active").toBool();
        const QString status = event.value("status").toString();
        QString link = event.value("link").toString();
        const QStringList links = {QStringLiteral("unpaired"), QStringLiteral("bluetooth-off"),
            QStringLiteral("scanning"), QStringLiteral("connected"), QStringLiteral("authorized"),
            QStringLiteral("stopped"), QStringLiteral("error")};
        if (!links.contains(link)) {
            qWarning() << "TeslaClient: unknown phone-key link" << link;
            link = QStringLiteral("error");
        }
        const bool activeChanged = m_phoneKeyActive != active;
        const bool statusChanged = m_phoneKeyStatus != status;
        const bool linkChanged = m_phoneKeyLink != link;
        m_phoneKeyActive = active;
        m_phoneKeyStatus = status;
        m_phoneKeyLink = link;
        if (activeChanged) emit phoneKeyActiveChanged();
        if (statusChanged) emit phoneKeyStatusChanged();
        if (linkChanged) emit phoneKeyLinkChanged();
        if (activeChanged || statusChanged || linkChanged)
            emit phoneKeyStateChanged(active, link, status);
    } else if (type == "phone_key_event") {
        emit phoneKeyEvent(event.value("kind").toString(), event.value("vin").toString(),
                          event.value("time").toString(), error);
    } else if (type == "command_finished") {
        actionEnds(id);
        emit commandFinished(id, ok, event.value("stdout").toString(),
                             event.value("stderr").toString(), event.value("exit_code").toInt(),
                             event.value("via").toString());
    } else if (type == "command_error") {
        actionEnds(id);
        emit commandError(id, error);
    } else if (type == "key_generated") {
        actionEnds(id);
        emit keyGenerated(id, ok, event.value("pem").toString(), error,
                          event.value("unusable").toBool());
    } else if (type == "paired") {
        actionEnds(id);
        emit paired(id, ok, event.value("output").toString(), error);
    } else if (type == "config_saved") {
        emit configSaved(ok, error);
    } else if (type == "automagic_export_finished") {
        m_automagicExportBusy = false;
        emit automagicExportBusyChanged();
        emit automagicExportFinished(ok, event.value("path").toString(), error);
    } else if (type == "config_loaded") {
        applyConfig(event);
        emit configLoaded();
    } else if (type == "destination_previewed") {
        emit destinationPreviewed(id, ok, event.value("kind").toString(),
                                  event.value("value1").toString(), event.value("value2").toString(), error);
    } else if (type == "share_finished") {
        actionEnds(id);
        emit shareFinished(id, ok, event.value("output").toString(), error);
    } else if (type == "home_assistant_connected") {
        emit homeAssistantConnected(id, ok, event.value("controls").toInt(),
                                    event.value("readings").toInt(), error,
                                    event.value("warning").toString());
    } else if (type == "fleet_login_started") {
        emit fleetLoginStarted(id, ok, event.value("url").toString(), error);
    } else if (type == "changelog") {
        emit changelogReceived(id, event.value("releases").toArray().toVariantList());
    } else if (type == "fleet_connected") {
        emit fleetConnected(id, ok, error, event.value("warning").toString());
    } else if (type == "forgotten") {
        emit forgotten(event.value("service").toString(), ok, error);
    } else if (type == "setting_not_saved") {
        emit settingNotSaved(event.value("setting").toString(), error);
    } else if (type == "setting_saved") {
        emit settingSaved(event.value("setting").toString());
    } else if (type == "app_key_fetched") {
        emit appKeyFetched(id, ok, event.value("key").toString(), error);
    } else if (type == "update_available") {
        emit updateAvailable(event.value("version").toString(), event.value("url").toString());
    } else if (type == "status_refresh_requested") {
        emit statusRefreshRequested();
    } else if (type == "vehicle_status") {
        emit vehicleStatusReceived(event.value("vin").toString(), event.value("command").toString(),
                                   event.value("stdout").toString());
    } else if (!type.isEmpty()) {
        qWarning() << "TeslaClient: unknown notification type" << type;
    } else {
        qWarning() << "TeslaClient: notification without type" << json;
    }
}

void TeslaClient::submit(const QJsonObject &request)
{
    const QByteArray json = QJsonDocument(request).toJson(QJsonDocument::Compact);
    if (runtime_submit(m_runtime, json.constData()))
        return;
    const QString error = QStringLiteral("Control runtime unavailable or request queue full");
    const QString op = request.value("op").toString();
    const QString id = request.value("request_id").toString();
    actionEnds(id);
    if (op == "generate_key") emit keyGenerated(id, false, QString(), error, false);
    else if (op == "pair") emit paired(id, false, QString(), error);
    else if (op == "set_config") emit configSaved(false, error);
    else if (op == "preview_destination") emit destinationPreviewed(id, false, QString(), QString(), QString(), error);
    else if (op == "share_destination") emit shareFinished(id, false, QString(), error);
    else if (op == "fetch_app_key") emit appKeyFetched(id, false, QString(), error);
    else if (op == "connect_home_assistant") emit homeAssistantConnected(id, false, 0, 0, error, QString());
    else if (op == "start_fleet_login") emit fleetLoginStarted(id, false, QString(), error);
    else if (op == "finish_fleet_login" || op == "check_fleet") emit fleetConnected(id, false, error, QString());
    else if (op == "run" || op == "status") emit commandError(id, error);
    else if (op == "changelog") emit changelogFailed(id);
    else if (op == "forget_home_assistant") emit forgotten(QStringLiteral("home_assistant"), false, error);
    else if (op == "forget_fleet") emit forgotten(QStringLiteral("fleet_api"), false, error);
    else if (op == "set_notification" || op == "set_phone_may_sleep" || op == "set_update_check"
             || op == "set_remote" || op == "set_key_name")
        emit settingNotSaved(op, error);
    else if (op == "get_config") {
        setConfigError(error);
        emit configLoadError(error);
    }
    else if (op == "export_automagic") {
        m_automagicExportBusy = false;
        emit automagicExportBusyChanged();
        emit automagicExportFinished(false, QString(), error);
    }
    else qWarning() << error << op;
}

namespace {
// Sets `field` to `value`: whether it changed.
template <typename T>
bool assign(T &field, const T &value)
{
    if (field == value)
        return false;
    field = value;
    return true;
}
}

void TeslaClient::applyConfig(const QJsonObject &event)
{
    // Assign everything before notifying, so a handler reacting to one
    // change (e.g. vinChanged) already sees the rest of the new reply.
    const bool hasKey = event.value("has_key").toBool();
    QStringList notificationActions;
    for (const QJsonValue &action : event.value("notification_actions").toArray())
        notificationActions.append(action.toString());
    const bool vinChanged = assign(m_vin, event.value("vin").toString());
    const bool modelChanged = assign(m_model, event.value("model").toString());
    // Notified by configLoaded, which follows every reply.
    m_keyName = event.value("key_name").toString();
    m_connectTimeoutSec = event.value("connect_timeout_sec").toInt();
    m_commandTimeoutSec = event.value("command_timeout_sec").toInt();
    const bool hasKeyChanged = assign(m_hasKey, hasKey);
    // Each pair always assigned both: | rather than ||.
    const bool pemChanged =
        assign(m_publicKeyPem, hasKey ? event.value("pem").toString() : QString())
        | assign(m_publicKeyHex, hasKey ? event.value("point").toString() : QString());
    const bool coverChanged =
        assign(m_coverLeftAction, event.value("cover_left_action").toString(QStringLiteral("frunk-open")))
        | assign(m_coverRightAction, event.value("cover_right_action").toString(QStringLiteral("trunk-open")));
    const bool vehicleNameChanged = assign(m_vehicleName, event.value("vehicle_name").toString());
    const bool notificationChanged =
        assign(m_notificationEnabled, event.value("notification_enabled").toBool())
        | assign(m_notificationActions, notificationActions);
    const bool phoneMaySleepChanged = assign(m_phoneMaySleep, event.value("phone_may_sleep").toBool());
    const bool updateCheckChanged = assign(m_updateCheck, event.value("update_check").toBool(true));
    const bool remoteChanged =
        assign(m_remoteMode, event.value("remote_mode").toString(QStringLiteral("off")))
        | assign(m_remoteUsable, event.value("remote_usable").toBool())
        | assign(m_homeAssistantUrl, event.value("home_assistant_url").toString())
        | assign(m_homeAssistantControls, event.value("home_assistant_controls").toInt())
        | assign(m_homeAssistantReadings, event.value("home_assistant_readings").toInt())
        | assign(m_fleetClientId, event.value("fleet_client_id").toString())
        | assign(m_fleetRegion, event.value("fleet_region").toString())
        | assign(m_fleetRedirectUri, event.value("fleet_redirect_uri").toString());
    const bool keyNamesChanged = assign(m_keyNames, event.value("key_names").toObject().toVariantMap());
    const bool changelogPendingChanged = assign(m_changelogPending, event.value("changelog_pending").toBool());
    const bool readyChanged = assign(m_configReady, true);
    const bool errorChanged = assign(m_configError, QString());
    if (vinChanged) emit this->vinChanged();
    if (modelChanged) emit this->modelChanged();
    if (hasKeyChanged) emit this->hasKeyChanged();
    if (pemChanged) emit publicKeyPemChanged();
    if (coverChanged) emit coverActionsChanged();
    if (vehicleNameChanged) emit this->vehicleNameChanged();
    if (notificationChanged) emit notificationSettingsChanged();
    if (phoneMaySleepChanged) emit this->phoneMaySleepChanged();
    if (updateCheckChanged) emit this->updateCheckChanged();
    if (remoteChanged) emit this->remoteChanged();
    if (keyNamesChanged) emit this->keyNamesChanged();
    if (changelogPendingChanged) emit this->changelogPendingChanged();
    if (errorChanged) emit configErrorChanged();
    if (readyChanged) emit configReadyChanged();
}

void TeslaClient::setConfigError(const QString &error)
{
    if (m_configError == error)
        return;
    m_configError = error;
    emit configErrorChanged();
}

QString TeslaClient::appVersion() const { return QString::fromLatin1(APP_VERSION); }
QString TeslaClient::phoneKeyStatus() const { return m_phoneKeyStatus; }

void TeslaClient::runCommand(const QString &requestId, const QString &cmd, const QVariantList &args,
                             bool refreshStatus, const QString &keyName)
{
    // Every caller passes strings (the dialogs' values, the catalog's
    // fixed arguments, String() of the car's numbers).
    QJsonArray values;
    for (const QVariant &arg : args) {
        values.append(arg.toString());
    }
    // Any command holds Rust's slot until it ends; only the dashboard's
    // status reading (readStatus) gives way to one.
    actionBegins(requestId);
    submit({{"op", "run"}, {"request_id", requestId}, {"cmd", cmd}, {"args", values},
            {"refresh_status", refreshStatus}, {"key_name", keyName}});
}

void TeslaClient::readStatus(const QString &requestId)
{
    submit({{"op", "status"}, {"request_id", requestId}});
}

void TeslaClient::actionBegins(const QString &requestId)
{
    const bool was = actionRunning();
    m_actions.insert(requestId);
    if (!was)
        emit actionRunningChanged();
}

void TeslaClient::actionEnds(const QString &requestId)
{
    if (m_actions.remove(requestId) && m_actions.isEmpty())
        emit actionRunningChanged();
}

// Both hold Rust's one command's place: shown as an action running, so
// no other command is offered meanwhile (Rust would refuse it). Each has
// its own request ID (`newRequestId`, the page's before it submits: a
// failure to submit answers at once): a second one refused does not end
// the first.
void TeslaClient::generateKey(const QString &requestId, bool force)
{
    actionBegins(requestId);
    submit({{"op", "generate_key"}, {"request_id", requestId}, {"force", force}});
}
void TeslaClient::pair(const QString &requestId)
{
    actionBegins(requestId);
    submit({{"op", "pair"}, {"request_id", requestId}});
}

void TeslaClient::setConfig(const QString &vin, const QString &model, const QString &keyName,
                            int connectTimeoutSec, int commandTimeoutSec,
                            const QString &coverLeftAction, const QString &coverRightAction)
{
    submit({{"op", "set_config"}, {"vin", vin}, {"model", model}, {"key_name", keyName},
            {"connect_timeout_sec", connectTimeoutSec}, {"command_timeout_sec", commandTimeoutSec},
            {"cover_left_action", coverLeftAction}, {"cover_right_action", coverRightAction}});
}

void TeslaClient::setNotificationSettings(bool enabled, const QStringList &actions)
{
    submit({{"op", "set_notification"}, {"enabled", enabled},
            {"actions", QJsonArray::fromStringList(actions)}});
}

void TeslaClient::setPhoneMaySleep(bool enabled)
{
    submit({{"op", "set_phone_may_sleep"}, {"enabled", enabled}});
}

void TeslaClient::setUpdateCheck(bool enabled)
{
    submit({{"op", "set_update_check"}, {"enabled", enabled}});
}

void TeslaClient::skipUpdate(const QString &version)
{
    submit({{"op", "skip_update"}, {"version", version}});
}

void TeslaClient::fetchAppKey(const QString &requestId, const QString &domain)
{
    submit({{"op", "fetch_app_key"}, {"request_id", requestId}, {"domain", domain}});
}

void TeslaClient::connectHomeAssistant(const QString &requestId, const QString &url,
                                       const QString &token)
{
    submit({{"op", "connect_home_assistant"}, {"request_id", requestId}, {"url", url},
            {"token", token}});
}

void TeslaClient::setRemote(const QString &mode) { submit({{"op", "set_remote"}, {"mode", mode}}); }

void TeslaClient::startFleetLogin(const QString &requestId, const QString &clientId,
                                  const QString &clientSecret, const QString &redirectUri,
                                  const QString &region)
{
    submit({{"op", "start_fleet_login"}, {"request_id", requestId}, {"client_id", clientId},
            {"client_secret", clientSecret}, {"redirect_uri", redirectUri}, {"region", region}});
}

void TeslaClient::finishFleetLogin(const QString &requestId, const QString &url)
{
    submit({{"op", "finish_fleet_login"}, {"request_id", requestId}, {"url", url}});
}

void TeslaClient::checkFleet(const QString &requestId)
{
    submit({{"op", "check_fleet"}, {"request_id", requestId}});
}

void TeslaClient::forgetFleet() { submit({{"op", "forget_fleet"}}); }

void TeslaClient::cancelFleetLogin() { submit({{"op", "cancel_fleet_login"}}); }

bool TeslaClient::isFleetRedirect(const QString &url, const QString &redirect) const
{
    return fleet_is_redirect(url.toUtf8().constData(), redirect.toUtf8().constData());
}

void TeslaClient::forgetHomeAssistant() { submit({{"op", "forget_home_assistant"}}); }

void TeslaClient::requestChangelog(const QString &requestId, bool unseen)
{
    submit({{"op", "changelog"}, {"request_id", requestId}, {"unseen", unseen}});
}

void TeslaClient::markChangelogSeen() { submit({{"op", "changelog_seen"}}); }

void TeslaClient::setKeyName(const QString &publicKey, const QString &name)
{
    submit({{"op", "set_key_name"}, {"public_key", publicKey}, {"name", name}});
}

void TeslaClient::refreshConfig() { submit({{"op", "get_config"}}); }

void TeslaClient::previewDestination(const QString &requestId, const QString &text)
{
    submit({{"op", "preview_destination"}, {"request_id", requestId}, {"text", text}});
}

void TeslaClient::shareDestination(const QString &requestId, const QString &text)
{
    actionBegins(requestId);
    submit({{"op", "share_destination"}, {"request_id", requestId}, {"text", text}});
}

void TeslaClient::logPowerState(const QString &state) { submit({{"op", "log_ui"}, {"message", state}}); }

void TeslaClient::onApplicationStateChanged(Qt::ApplicationState state)
{
    // Sailfish reports only Active/Inactive, never ApplicationSuspended:
    // Rust tells a system suspend from the kernel's clocks itself.
    const char *name = "unknown";
    switch (state) {
    case Qt::ApplicationActive: name = "active"; break;
    case Qt::ApplicationInactive: name = "inactive"; break;
    case Qt::ApplicationHidden: name = "hidden"; break;
    case Qt::ApplicationSuspended: name = "suspended"; break;
    }
    submit({{"op", "application_state"}, {"state", name}});
}

void TeslaClient::exportAutomagicFlows()
{
    if (m_automagicExportBusy)
        return;
    m_automagicExportBusy = true;
    emit automagicExportBusyChanged();
    submit({{"op", "export_automagic"},
            {"documents_dir", QStandardPaths::writableLocation(QStandardPaths::DocumentsLocation)}});
}
