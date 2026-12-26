// SPDX-License-Identifier: Apache-2.0
#pragma once
#include <smallthingz/central/panel.hpp>

namespace central {
using namespace smallthingz::central;
constexpr int frameLimit = 1024 * 1024;

inline bool decimal(QString s, quint64 &n) {
    bool ok;
    n = s.toULongLong(&ok);
    return ok && n && QString::number(n) == s;
}

inline bool printable(const QString &s, int max) {
    if (s.trimmed().isEmpty() || s.size() > max) return false;
    for (auto c : s)
        if (c.category() == QChar::Other_Control || c.category() == QChar::Other_Format ||
            c.isNonCharacter() || c == QChar::LineSeparator || c == QChar::ParagraphSeparator) return false;
    return true;
}

// This decoder is only used on the private stdout pipe of the pinned adapter.
// A generation is local to one child process. Never reuse it across restarts.
struct Session {
    QJsonObject previous;
    quint64 generation = 0, revision = 0;
    QString pending;
    bool accept(const QByteArray &line, Snapshot &s) {
        if (line.size() > frameLimit || QString::fromUtf8(line).toUtf8() != line) return false;
        const auto env = QJsonDocument::fromJson(line).object();
        if (env["v"] != QJsonValue(1)) return false;
        bool reply = !pending.isEmpty() && env.size() == 4 && env["id"].toString() == pending &&
                     env["ok"] == QJsonValue(true);
        if (!reply && !(env.size() == 3 && env["event"] == "snapshot")) return false;
        const auto body = env["snapshot"].toObject();
        const auto scope = body["generation"].toString();
        quint64 g, r;
        if (body.size() != 10 || !scope.startsWith("view-") || !decimal(scope.mid(5), g) ||
            !decimal(body["snapshot_revision"].toString(), r) || g < generation || r < revision ||
            (r == revision && previous != body) ||
            (g == generation && body["status"] != previous["status"]) ||
            body["mail"] != "unavailable" || body["pairing"] != QJsonValue(QJsonArray{}) ||
            !body["devices"].isArray()) return false;
        for (auto key : {"can_pair", "can_create_account", "can_join", "can_sync"})
            if (body[key] != QJsonValue(false)) return false;
        Snapshot result;
        const auto rows = body["devices"].toArray();
        const bool live = body["status"] == "ready";
        if (!live && (body["status"] != "offline" || !rows.empty())) return false;
        if (rows.size() > 2048) return false;
        QSet<QString> ids;
        int current = 0;
        static const QMap<QString, QString> routes {
            {"linked","Linked"}, {"unknown","Route unknown"}, {"direct","Direct route"},
            {"direct_local","Local route"}, {"relay","Relay route"}};
        for (auto value : rows) {
            const auto row = value.toObject();
            const auto id = row["id"].toString(), name = row["name"].toString();
            const auto route = routes.value(row["route"].toString());
            if (row.size()!=6 || !row["current"].isBool() || !row["revoked"].isBool() ||
                !printable(id,192) || ids.contains(id) || !printable(name,256) ||
                !printable(row["platform"].toString(),128) || route.isEmpty()) return false;
            ids.insert(id);
            if (row["current"].toBool()) {
                if (row["revoked"].toBool() || ++current != 1) return false;
            } else if (!row["revoked"].toBool()) {
                if (result.devices.size() == 128) return false;
                result.devices.append(Device{id,name,route,r});
            }
        }
        if (live && current != 1) return false;
        result.available = live;
        result.owner.scope = scope;
        result.actionRevision = r;
        result.status = "Local provider verified. Device linking is unavailable in this version.";
        result.mailStatus = "Account enrollment and mail sync are unavailable in this version.";
        previous = body;
        revision = r;
        generation = g;
        if (reply) pending.clear();
        s = result;
        return true;
    }
};
}
