#include "linkreceiver.h"

#include <QDBusConnection>
#include <QUrl>

namespace {
// A link is a few hundred characters; the queue is for links arriving
// before QML is up, a handful at most. Any session process can call.
const int maxLength = 4096;
const int maxQueued = 8;
}

LinkReceiver::LinkReceiver(QObject *parent) : QObject(parent) {}

bool LinkReceiver::registerObject()
{
    return QDBusConnection::sessionBus().registerObject(
        QStringLiteral("/org/electriceel/Link"), this, QDBusConnection::ExportScriptableSlots);
}

QStringList LinkReceiver::takeLinks()
{
    QStringList links;
    links.swap(m_links);
    return links;
}

void LinkReceiver::openUrl(const QStringList &urls)
{
    bool added = false;
    for (const QString &url : urls) {
        const QString scheme = QUrl(url).scheme().toLower();
        if (url.size() > maxLength
                || (scheme != QLatin1String("https") && scheme != QLatin1String("http")
                    && scheme != QLatin1String("geo")))
            continue;
        if (m_links.size() >= maxQueued)
            m_links.removeFirst();
        m_links.append(url);
        added = true;
    }
    if (added)
        emit linksReceived();
}
