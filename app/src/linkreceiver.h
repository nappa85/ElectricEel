#ifndef LINKRECEIVER_H
#define LINKRECEIVER_H

#include <QObject>
#include <QStringList>

// Links the system hands ElectricEel (harbour-electric-eel.desktop's
// x-url-handler and geo entries): tesla.com/_ak/<domain> app keys and map
// links. Lipstick calls org.electriceel.Link1.openUrl on the app's D-Bus
// name; when the app is not running, Sailjail starts it (ExecDBus) and the
// call waits until the name is owned. So the object is registered before
// QML loads, as QML's DBusAdaptors claim the name: otherwise the first
// link after a start would find no object. Links wait here until QML
// takes them.
class LinkReceiver : public QObject
{
    Q_OBJECT
    Q_CLASSINFO("D-Bus Interface", "org.electriceel.Link1")

public:
    explicit LinkReceiver(QObject *parent = nullptr);
    bool registerObject();
    // The links received since the last call, oldest first.
    Q_INVOKABLE QStringList takeLinks();

public slots:
    Q_SCRIPTABLE void openUrl(const QStringList &urls);

signals:
    void linksReceived();

private:
    QStringList m_links;
};

#endif // LINKRECEIVER_H
