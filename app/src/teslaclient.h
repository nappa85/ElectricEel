#ifndef TESLACLIENT_H
#define TESLACLIENT_H

#include <QElapsedTimer>
#include <QObject>
#include <QStringList>
#include <QVariantList>
#include <QJsonObject>

struct Runtime;

// Qt-only adapter: marshal UI actions and render Rust's pushed notifications.
// No worker, timers, BLE lifecycle decisions or power-management logic.
class TeslaClient : public QObject
{
    Q_OBJECT
    Q_PROPERTY(QString appVersion READ appVersion CONSTANT)
    // The persisted configuration, owned here so pages bind to one copy
    // instead of each caching broadcast replies. Change signals fire only
    // when a value actually changes; configLoaded still reports every reply.
    Q_PROPERTY(QString vin READ vin NOTIFY vinChanged)
    Q_PROPERTY(QString model READ model NOTIFY modelChanged)
    Q_PROPERTY(bool hasKey READ hasKey NOTIFY hasKeyChanged)
    Q_PROPERTY(QString publicKeyPem READ publicKeyPem NOTIFY publicKeyPemChanged)
    // True once any configuration reply arrived. A later failed reload keeps
    // the last good values and only sets configError.
    Q_PROPERTY(bool configReady READ configReady NOTIFY configReadyChanged)
    Q_PROPERTY(QString configError READ configError NOTIFY configErrorChanged)
    Q_PROPERTY(QString coverLeftAction READ coverLeftAction NOTIFY coverActionsChanged)
    Q_PROPERTY(QString coverRightAction READ coverRightAction NOTIFY coverActionsChanged)
    // The car's own name as last read from / written to the vehicle.
    Q_PROPERTY(QString vehicleName READ vehicleName NOTIFY vehicleNameChanged)
    Q_PROPERTY(bool notificationEnabled READ notificationEnabled NOTIFY notificationSettingsChanged)
    Q_PROPERTY(QStringList notificationActions READ notificationActions NOTIFY notificationSettingsChanged)
    // Whether the phone may sleep while the car is away (honoured only with
    // bluetoothd's ConnectDevice, see SettingsPage).
    Q_PROPERTY(bool phoneMaySleep READ phoneMaySleep NOTIFY phoneMaySleepChanged)
    // Settings → "Check for updates": once a day, Rust asks GitHub for the
    // latest release and reports a newer one through updateAvailable.
    Q_PROPERTY(bool updateCheck READ updateCheck NOTIFY updateCheckChanged)
    // How commands reach the car out of Bluetooth range: "off" or
    // "home_assistant" (Rust's ha.rs), Home Assistant's address and the number
    // of the car's controls (Tesla Fleet) and telemetry readings (Tesla Fleet
    // Telemetry) found there. The token never leaves Rust.
    Q_PROPERTY(QString remoteMode READ remoteMode NOTIFY remoteChanged)
    Q_PROPERTY(QString homeAssistantUrl READ homeAssistantUrl NOTIFY remoteChanged)
    Q_PROPERTY(int homeAssistantControls READ homeAssistantControls NOTIFY remoteChanged)
    Q_PROPERTY(int homeAssistantReadings READ homeAssistantReadings NOTIFY remoteChanged)
    // The Fleet API login: its developer app and region ("north_america",
    // "europe"); empty when not logged in.
    Q_PROPERTY(QString fleetClientId READ fleetClientId NOTIFY remoteChanged)
    Q_PROPERTY(QString fleetRegion READ fleetRegion NOTIFY remoteChanged)
    // The names the user gave the car's keys, by public key (lowercase hex
    // point): the car keeps none.
    Q_PROPERTY(QVariantMap keyNames READ keyNames NOTIFY keyNamesChanged)
    // This version's "What's new" has not been shown yet.
    Q_PROPERTY(bool changelogPending READ changelogPending NOTIFY changelogPendingChanged)
    Q_PROPERTY(QString phoneKeyStatus READ phoneKeyStatus NOTIFY phoneKeyStatusChanged)
    Q_PROPERTY(bool phoneKeyActive READ phoneKeyActive NOTIFY phoneKeyActiveChanged)
    Q_PROPERTY(QString phoneKeyLink READ phoneKeyLink NOTIFY phoneKeyLinkChanged)
    Q_PROPERTY(bool automagicExportBusy READ automagicExportBusy NOTIFY automagicExportBusyChanged)

public:
    explicit TeslaClient(Runtime *runtime, QObject *parent = nullptr);
    ~TeslaClient() override;

    QString appVersion() const;
    QString vin() const { return m_vin; }
    QString model() const { return m_model; }
    bool hasKey() const { return m_hasKey; }
    QString publicKeyPem() const { return m_publicKeyPem; }
    bool configReady() const { return m_configReady; }
    QString configError() const { return m_configError; }
    QString coverLeftAction() const { return m_coverLeftAction; }
    QString coverRightAction() const { return m_coverRightAction; }
    QString vehicleName() const { return m_vehicleName; }
    bool notificationEnabled() const { return m_notificationEnabled; }
    QStringList notificationActions() const { return m_notificationActions; }
    bool phoneMaySleep() const { return m_phoneMaySleep; }
    bool updateCheck() const { return m_updateCheck; }
    QString remoteMode() const { return m_remoteMode; }
    QString homeAssistantUrl() const { return m_homeAssistantUrl; }
    int homeAssistantControls() const { return m_homeAssistantControls; }
    int homeAssistantReadings() const { return m_homeAssistantReadings; }
    QString fleetClientId() const { return m_fleetClientId; }
    QString fleetRegion() const { return m_fleetRegion; }
    QVariantMap keyNames() const { return m_keyNames; }
    bool changelogPending() const { return m_changelogPending; }
    QString phoneKeyStatus() const;
    bool phoneKeyActive() const { return m_phoneKeyActive; }
    QString phoneKeyLink() const { return m_phoneKeyLink; }
    bool automagicExportBusy() const { return m_automagicExportBusy; }

public slots:
    QString newRequestId(const QString &prefix, const QString &vin = QString()) const;
    // requestId is caller-chosen and echoed back on commandFinished/
    // commandError so QML can match replies to the triggering control.
    void runCommand(const QString &requestId, const QString &cmd, const QVariantList &args,
                    bool refreshStatus = false);
    void previewDestination(const QString &requestId, const QString &text);
    void shareDestination(const QString &requestId, const QString &text);
    void generateKey(bool force);
    void pair();
    void setConfig(const QString &vin, const QString &model, const QString &keyName,
                   int connectTimeoutSec, int commandTimeoutSec,
                   const QString &coverLeftAction, const QString &coverRightAction);
    // Applies the status-notification settings immediately and on their own.
    void setNotificationSettings(bool enabled, const QStringList &actions);
    // Applies the keep-awake mode immediately and on its own.
    void setPhoneMaySleep(bool enabled);
    void setUpdateCheck(bool enabled);
    // Only a release newer than this one notifies again.
    void skipUpdate(const QString &version);
    // Downloads the public key `domain` publishes for its app (a
    // tesla.com/_ak/<domain> link); answered by appKeyFetched.
    void fetchAppKey(const QString &requestId, const QString &domain);
    // Finds the car in Home Assistant at `url` with `token`; answered by
    // homeAssistantConnected, and remoteChanged once it is saved.
    void connectHomeAssistant(const QString &requestId, const QString &url, const QString &token);
    // How commands go out of Bluetooth range: "off", "home_assistant" or
    // "fleet_api" (as connected before); the others keep their settings and
    // tokens.
    void setRemote(const QString &mode);
    // A Fleet API login with the user's developer app: answered by
    // fleetLoginStarted with Tesla's login page, for the web view.
    void startFleetLogin(const QString &requestId, const QString &clientId,
                         const QString &clientSecret, const QString &redirectUri,
                         const QString &region);
    // The redirect address the login's web view stopped at; answered by
    // fleetConnected, and remoteChanged once it is saved.
    void finishFleetLogin(const QString &requestId, const QString &url);
    // Whether the Fleet API login works now; answered by fleetConnected.
    void checkFleet(const QString &requestId);
    // Deletes the Fleet API's refresh token from secure storage, and its
    // settings.
    void forgetFleet();
    // Deletes Home Assistant's token from secure storage, and its settings.
    void forgetHomeAssistant();
    // Names a key (hex, PEM or a .pem file, as add-key takes it); an empty
    // name forgets it. keyNamesChanged follows.
    void setKeyName(const QString &publicKey, const QString &name);
    // "What's new": the versions not seen yet (unseen), or all of them;
    // answered by changelogReceived.
    void requestChangelog(const QString &requestId, bool unseen);
    // "What's new" was shown: changelogPending turns false.
    void markChangelogSeen();
    void refreshConfig();
    void logPowerState(const QString &state);
    void exportAutomagicFlows();

signals:
    void commandFinished(const QString &requestId, bool ok, const QString &stdOut,
                         const QString &stdErr, int exitCode);
    void commandError(const QString &requestId, const QString &message);
    void keyGenerated(bool ok, const QString &publicKeyPem, const QString &errorMessage);
    void paired(bool ok, const QString &output, const QString &errorMessage);
    void configSaved(bool ok, const QString &errorMessage);
    void configLoadError(const QString &message);
    void configLoaded(const QString &vin, const QString &model, const QString &keyName,
                      int connectTimeoutSec, int commandTimeoutSec,
                      bool hasKey, const QString &publicKeyPem,
                      const QString &coverLeftAction, const QString &coverRightAction);
    void vinChanged();
    void modelChanged();
    void hasKeyChanged();
    void publicKeyPemChanged();
    void configReadyChanged();
    void configErrorChanged();
    void coverActionsChanged();
    void vehicleNameChanged();
    void notificationSettingsChanged();
    void phoneMaySleepChanged();
    void updateCheckChanged();
    // A release newer than this build, not skipped; url is its release page.
    void updateAvailable(const QString &version, const QString &url);
    // `key`: the hex of the public point, for add-key; empty on failure.
    void appKeyFetched(const QString &requestId, bool ok, const QString &key,
                       const QString &errorMessage);
    void homeAssistantConnected(const QString &requestId, bool ok, int controls, int readings,
                                const QString &errorMessage);
    void fleetLoginStarted(const QString &requestId, bool ok, const QString &url,
                           const QString &errorMessage);
    void fleetConnected(const QString &requestId, bool ok, const QString &errorMessage);
    void remoteChanged();
    void keyNamesChanged();
    void changelogPendingChanged();
    // Each release: {version, date ("2026-12-27"), changes: [text]}, newest
    // first.
    void changelogReceived(const QString &requestId, const QVariantList &releases);
    void phoneKeyStatusChanged();
    void phoneKeyActiveChanged();
    void phoneKeyLinkChanged();
    void phoneKeyStateChanged(bool active, const QString &link, const QString &status);
    void statusRefreshRequested();
    // A reading the phone key made while connected: the same stdout as
    // runCommand(command) would give.
    void vehicleStatusReceived(const QString &vin, const QString &command, const QString &stdOut);
    void phoneKeyEvent(const QString &kind, const QString &vin,
                       const QString &time, const QString &errorMessage);
    void automagicExportBusyChanged();
    void automagicExportFinished(bool ok, const QString &path, const QString &errorMessage);
    void destinationPreviewed(const QString &requestId, bool ok, const QString &kind,
                              const QString &value1, const QString &value2,
                              const QString &errorMessage);
    void shareFinished(const QString &requestId, bool ok, const QString &output,
                       const QString &errorMessage);

private slots:
    void deliverNotification(const QByteArray &json);
    void onApplicationStateChanged(Qt::ApplicationState state);

private:
    void submit(const QJsonObject &request);
    void applyConfig(const QJsonObject &event);
    void setConfigError(const QString &error);
    static void notification(void *context, const char *json);
    Runtime *m_runtime;
    QString m_vin;
    QString m_model;
    bool m_hasKey = false;
    QString m_publicKeyPem;
    bool m_configReady = false;
    QString m_configError;
    QString m_coverLeftAction = QStringLiteral("frunk-open");
    QString m_coverRightAction = QStringLiteral("trunk-open");
    QString m_vehicleName;
    bool m_notificationEnabled = false;
    QStringList m_notificationActions = {QStringLiteral("lock"), QStringLiteral("unlock")};
    bool m_phoneMaySleep = false;
    bool m_updateCheck = true;
    QString m_remoteMode = QStringLiteral("off");
    QString m_homeAssistantUrl;
    int m_homeAssistantControls = 0;
    int m_homeAssistantReadings = 0;
    QString m_fleetClientId;
    QString m_fleetRegion;
    QVariantMap m_keyNames;
    bool m_changelogPending = false;
    // Detects system suspend between application-state changes: the
    // monotonic clock stops during suspend while wall time keeps running.
    QElapsedTimer m_monotonic;
    qint64 m_wallMinusMonotonic = 0;
    QString m_phoneKeyStatus;
    bool m_phoneKeyActive = false;
    QString m_phoneKeyLink = QStringLiteral("stopped");
    bool m_automagicExportBusy = false;
};

#endif // TESLACLIENT_H
