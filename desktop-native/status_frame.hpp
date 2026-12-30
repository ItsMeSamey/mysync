// SPDX-License-Identifier: MIT
#pragma once
#include <smallthingz/central/panel.hpp>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSet>
#include <limits>

namespace centeral::desktop {
using smallthingz::central::Snapshot;
constexpr qsizetype FrameCap = 1024 * 1024;
inline bool keys(const QJsonObject &o, std::initializer_list<const char *> fields) {
    if (o.size() != qsizetype(fields.size())) return false;
    for (auto k : fields) if (!o.contains(QLatin1String(k))) return false;
    return true;
}
inline std::optional<quint64> decimal(const QJsonValue &v) {
    if (!v.isString()) return {};
    const auto s=v.toString();
    if (s.isEmpty() || s.size()>20) return {};
    for (auto c:s) if (c<QChar('0') || c>QChar('9')) return {};
    bool ok=false;
    auto n=s.toULongLong(&ok,10);
    if (!ok || !n || QString::number(n)!=s) return {};
    return n;
}
inline bool bounded(const QJsonValue &v, qsizetype n) {
    if (!v.isString()) return false;
    const auto s=v.toString();
    return !s.trimmed().isEmpty() && s.size()<=n && !s.contains(QChar(0));
}
inline QString displayName(QString s) {
    // Display only, never an action identity. Do not cut a surrogate pair.
    if (s.size()<=256) return s;
    s.truncate(255);
    if (!s.isEmpty() && s.at(s.size()-1).isHighSurrogate()) s.chop(1);
    return s + QChar(0x2026);
}
struct Frame {
    quint64 generation=0, revision=0;
    QJsonObject exact;
    Snapshot view;
};
inline std::optional<Frame> decode(const QJsonObject &o) {
    if (!keys(o,{"generation","snapshot_revision","status","devices","pairing","mail",
                 "can_pair","can_create_account","can_join","can_sync"})) return {};
    for (auto cap:{"can_pair","can_create_account","can_join","can_sync"})
        if (!o.value(QLatin1String(cap)).isBool() || o.value(QLatin1String(cap)).toBool()) return {};
    if (o.value("mail")!=QJsonValue(QStringLiteral("unavailable")) ||
        !o.value("pairing").isArray() || !o.value("pairing").toArray().isEmpty() ||
        !o.value("devices").isArray() || !o.value("generation").isString() ||
        !o.value("status").isString()) return {};
    const auto generation=o.value("generation").toString();
    if (!generation.startsWith("view-")) return {};
    auto gen=decimal(QJsonValue(generation.mid(5))), rev=decimal(o.value("snapshot_revision"));
    if (!gen || !rev) return {};
    Frame f; f.generation=*gen;f.revision=*rev;f.exact=o;
    auto rows=o.value("devices").toArray();
    const auto status=o.value("status").toString();
    // Do not show partial roster under a misleading current-owner assertion.
    if (rows.size()>128) return {};
    if (status=="offline") {
        if (!rows.isEmpty()) return {};
        return f;
    }
    if (status!="ready") return {};
    f.view.available=true;
    f.view.status=QStringLiteral("Local provider connected. Pairing and sync are unavailable.");
    f.view.mailStatus=QStringLiteral("Sync unavailable; enrollment is not enabled.");
    QSet<QString> seen;
    int current=0;
    for(const auto &v:rows) {
        if(!v.isObject()) return {};
        auto d=v.toObject();
        if (!keys(d,{"id","name","platform","current","revoked","route","sync"}) ||
            !bounded(d.value("id"),192) || !bounded(d.value("name"),512) ||
            !bounded(d.value("platform"),128) || !d.value("current").isBool() ||
            !d.value("revoked").isBool() || !d.value("route").isString() || !d.value("sync").isString()) return {};
        auto id=d.value("id").toString();
        if(seen.contains(id)) return {};
        seen.insert(id);
        const bool here=d.value("current").toBool(), revoked=d.value("revoked").toBool();
        if (here) { if (revoked) return {}; ++current; }
        const auto route=d.value("route").toString();
        QString state;
        if (route=="direct_local") state=QStringLiteral("Direct local");
        else if (route=="direct") state=QStringLiteral("Direct");
        else if (route=="relay") state=QStringLiteral("Relay");
        else if (route=="linked") state=QStringLiteral("Linked");
        else if (route=="unknown") state=QStringLiteral("Route unknown");
        else return {};
        const auto sync=d.value("sync").toString();
        if ((here || revoked || route=="linked") && sync!="unknown") return {};
        if (sync=="incompatible") state+=QStringLiteral(" · Update MySync");
        else if (sync=="current") state+=QStringLiteral(" · Inventory last reconciled");
        else if (sync=="retry_waiting") state+=QStringLiteral(" · Retry scheduled");
        else if (sync=="deferred") state+=QStringLiteral(" · Needs reconciliation");
        else if (sync!="unknown" && sync!="waiting_hello" && sync!="reconciling") return {};
        if (revoked) state=QStringLiteral("Revoked");
        else if (here) state=QStringLiteral("This device");
        f.view.devices.append(smallthingz::central::Device{id,displayName(d.value("name").toString()),state,1});
    }
    if (current!=1) return {};
    return f;
}

// One host process owns a monotonic stream. Whole-view epochs never reuse
// after offline, malformed/newer data or authenticated owner generation change.
// No host identity survives process retirement. No mutation capability exists.
class Frames {
    quint64 serial_=0, epoch_=0, lastGen_=0, lastRev_=0;
    QJsonObject last_;
    bool live_=false;
public:
    enum class Outcome { Accepted, Duplicate, Failed };
    void retire(Snapshot &out) {
        out={};
        if(serial_!=std::numeric_limits<quint64>::max()) out.serial=++serial_;
        live_=false;lastGen_=lastRev_=0;last_={};
    }
    Outcome apply(const QJsonObject &o, Snapshot &out) {
        auto f=decode(o);
        if (!f || f->generation<lastGen_ || f->revision<lastRev_ ||
            (f->revision==lastRev_ && f->exact!=last_) ||
            (f->generation==lastGen_ && f->view.available!=live_) ||
            serial_==std::numeric_limits<quint64>::max()) return Outcome::Failed;
        if (f->revision==lastRev_) return Outcome::Duplicate;
        if (f->view.available && (!live_ || f->generation!=lastGen_)) {
            if (epoch_==std::numeric_limits<quint64>::max()) return Outcome::Failed;
            ++epoch_;
        }
        live_=f->view.available;
        lastGen_=f->generation;lastRev_=f->revision;last_=f->exact;
        out=std::move(f->view);
        out.serial=++serial_;
        if (out.available) {
            // Opaque local display scope only; host owns authenticated context.
            out.owner={QStringLiteral("provider-view-%1").arg(epoch_),epoch_};
            out.actionRevision=f->revision;
            for (auto &d:out.devices) d.revision=f->revision;
        }
        return Outcome::Accepted;
    }
    QString generation() const { return lastGen_ ? QStringLiteral("view-%1").arg(lastGen_) : QString(); }
};
} // namespace centeral::desktop
