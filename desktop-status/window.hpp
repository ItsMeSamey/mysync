// SPDX-License-Identifier: Apache-2.0
#pragma once
#include "status.hpp"

namespace central {
inline QString verifiedHost() {
    const QString path = "/usr/bin/centeral-ui-host";
    QFileInfo info(path);
    if (!info.isFile() || info.isSymLink() || !info.isExecutable() || info.ownerId() != 0 ||
        info.size() != 5193072 || (info.permissions() & (QFile::WriteGroup|QFile::WriteOther))) return {};
    QFile file(path);
    QCryptographicHash hash(QCryptographicHash::Sha256);
    if (!file.open(QIODevice::ReadOnly) || !hash.addData(&file) ||
        hash.result().toHex() != "b2c40a333b80d41e006810583fab02a687cef5b0cf193bba8e1f9fe8bc92979a")
        return {};
    return path;
}

enum class Result { Checking, Missing, Failed, Offline, Ready };
class Window final : public QWidget {
    Result result = Result::Checking;
    Panel *panel = new Panel({},this);
    QLabel *notice = new QLabel(this);
    QPushButton *refresh = new QPushButton("Refresh",this);
    QProcess *host = nullptr;
    QTimer deadline, check;
    QByteArray input;
    Session session;
    quint64 serial=0, epoch=0, counter=0;
    void retire(QString why, Result reason = Result::Failed) {
        result = reason;
        check.stop();
        deadline.stop();
        Snapshot unavailable;
        unavailable.serial = ++serial;
        panel->bind(unavailable);
        notice->setText(why);
        refresh->setEnabled(true);
        if (host) {
            host->disconnect(this);
            host->closeWriteChannel();
            host->kill();
            host->deleteLater();
            host = nullptr;
        }
        session = {};
        input.clear();
        counter = 0;
    }
    void receive() {
        while (host && host->bytesAvailable()) {
            input += host->read(16384);
            qsizetype end;
            while ((end = input.indexOf('\n')) >= 0) {
                Snapshot s;
                const auto generation = session.generation;
                if (!session.accept(input.left(end),s)) return retire("Unrecognized provider response.");
                input.remove(0,end+1);
                s.serial = ++serial;
                if (generation != session.generation) ++epoch;
                s.owner.epoch = epoch;
                if (!panel->bind(s)) return retire("Device status could not be verified.");
                result = s.available ? Result::Ready : Result::Offline;
                notice->setText(s.available ? "Read-only device status" :
                    "No active provider session. An independently activated provider is required.");
                if (session.pending.isEmpty()) {
                    deadline.stop();
                    refresh->setEnabled(true);
                    check.start();
                }
            }
            if (input.size() > frameLimit) return retire("Provider response too large.");
        }
    }
    void query() {
        if (!host || !session.pending.isEmpty()) return;
        refresh->setEnabled(false);
        check.stop();
        session.pending = QString::number(++counter);
        QJsonObject request{{"v",1},{"id",session.pending},{"op","snapshot"},
                            {"generation",session.previous["generation"].toString()}};
        const auto line = QJsonDocument(request).toJson(QJsonDocument::Compact) + '\n';
        if (host->write(line) != line.size()) return retire("Could not refresh device status.");
        deadline.start();
    }
    void start() {
        if (host) return query();
#ifdef CENTRAL_TESTS
        const QString path = QCoreApplication::applicationFilePath();
#else
        const QString path = verifiedHost();
#endif
        if (path.isEmpty()) return retire("The required Central status adapter is missing or incompatible.", Result::Missing);
        host = new QProcess(this);
        host->setStandardErrorFile(QProcess::nullDevice());
        connect(host,&QProcess::readyReadStandardOutput,this,[this]{receive();});
        connect(host,&QProcess::finished,this,[this]{retire("The status adapter closed.");});
        connect(host,&QProcess::errorOccurred,this,[this]{retire("The status adapter is unavailable.");});
        refresh->setEnabled(false);
        notice->setText("Checking the local provider…");
        deadline.start();
        host->start(path,{"--desktop-stdio-v1"});
    }
public:
    Result status() const { return result; }
    Window() {
        setWindowTitle("Central Device Status");
        resize(500,520);
        auto *layout = new QVBoxLayout(this);
        auto *row = new QHBoxLayout;
        notice->setWordWrap(true);
        notice->setTextFormat(Qt::PlainText);
        row->addWidget(notice,1);
        row->addWidget(refresh);
        layout->addLayout(row);
        layout->addWidget(panel,1);
        deadline.setSingleShot(true);
        deadline.setInterval(12000);
        check.setSingleShot(true);
        check.setInterval(30000);
        connect(refresh,&QPushButton::clicked,this,[this]{start();});
        connect(&deadline,&QTimer::timeout,this,[this]{retire("Local provider timed out.");});
        connect(&check,&QTimer::timeout,this,[this]{query();});
        start();
    }
    ~Window() override {
        if (host) {
            host->disconnect(this);
            host->closeWriteChannel();
            if (!host->waitForFinished(300)) host->kill();
        }
        panel->dispose();
    }
};
}
