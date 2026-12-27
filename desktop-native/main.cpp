// SPDX-License-Identifier: GPL-3.0-only
#include "status_frame.hpp"
#include <QApplication>
#include <QProcess>
#include <QPushButton>
#include <QTimer>
#include <QVBoxLayout>
#include <QWidget>

namespace centeral::desktop {
class Desktop final : public QWidget {
    smallthingz::central::Panel panel_;
    QPushButton refresh_{QStringLiteral("Refresh")};
    QProcess host_;
    QTimer deadline_, stop_;
    Frames frames_;
    QByteArray line_;
    quint64 nextId_=0, pending_=0;
    bool failed_=false, received_=false, closing_=false;

    void enableRefresh() {
        refresh_.setEnabled(!closing_ && !pending_ &&
            (host_.state()==QProcess::NotRunning || (!failed_ && received_)));
    }
    void retire() {
        Snapshot view;
        frames_.retire(view);
        if(view.serial) panel_.bind(view);
        pending_=nextId_=0;received_=false;
        line_.clear();
    }
    void fail() {
        if (failed_) return;
        failed_=true; deadline_.stop();retire();enableRefresh();
        if(host_.state()!=QProcess::NotRunning) {
            host_.closeWriteChannel();
            stop_.start(500);
        }
    }
    void startHost() {
        if (closing_ || host_.state()!=QProcess::NotRunning) return;
        failed_=false;retire();
        host_.setProgram(QStringLiteral("/usr/bin/centeral-ui-host"));
        host_.setArguments({QStringLiteral("--desktop-stdio-v1")});
        // Host is the only authenticated IPC actor; no endpoint or key
        // reads here. Discard child stderr, never forward private output.
        host_.setStandardErrorFile(QProcess::nullDevice());
        deadline_.start(10000);
        host_.start();
        enableRefresh();
    }
    void frame(const QByteArray &raw) {
        QJsonParseError error;
        auto doc=QJsonDocument::fromJson(raw,&error);
        if(error.error!=QJsonParseError::NoError || !doc.isObject()) {fail();return;}
        auto o=doc.object();
        if(!o.value("v").isDouble() || o.value("v").toDouble()!=1.0 || !o.value("snapshot").isObject()) {fail();return;}
        if(keys(o,{"v","event","snapshot"}) && o.value("event")==QJsonValue(QStringLiteral("snapshot"))) {
            // A startup/endpoint/status event is not a refresh receipt.
        } else if(keys(o,{"v","id","ok","snapshot"}) && o.value("ok").isBool() &&
                  o.value("ok").toBool() && pending_ && decimal(o.value("id"))==pending_) {
            pending_=0;deadline_.stop();
        } else {fail();return;}
        Snapshot view;
        const auto result=frames_.apply(o.value("snapshot").toObject(),view);
        if(result==Frames::Outcome::Failed ||
           (result==Frames::Outcome::Accepted && !panel_.bind(view))) {fail();return;}
        if(!received_) {received_=true;if(!pending_)deadline_.stop();}
        enableRefresh();
    }
    void readFrames() {
        while(!failed_ && host_.bytesAvailable()>0) {
            const auto chunk=host_.read(16384);
            if(chunk.isEmpty()) {fail();return;}
            for(char c:chunk) {
                if(c=='\n') {
                    auto complete=std::move(line_);line_.clear();
                    frame(complete);
                    if(failed_) return;
                } else {
                    if(line_.size()>=FrameCap) {fail();return;}
                    line_.append(c);
                }
            }
        }
    }
    void requestRefresh() {
        if(host_.state()==QProcess::NotRunning) {startHost();return;}
        if(failed_ || !received_ || pending_ || nextId_==std::numeric_limits<quint64>::max())return;
        pending_=++nextId_;
        QJsonObject cmd{{"v",1},{"id",QString::number(pending_)},{"op","snapshot"},{"generation",frames_.generation()}};
        auto bytes=QJsonDocument(cmd).toJson(QJsonDocument::Compact)+'\n';
        if(host_.write(bytes)!=bytes.size()){fail();return;}
        deadline_.start(10000);enableRefresh();
    }
public:
    Desktop():panel_([](smallthingz::central::Action){ /* read-only host: no mutation dispatch */ }) {
        auto layout=new QVBoxLayout(this);
        layout->addWidget(&panel_,1);layout->addWidget(&refresh_);
        setWindowTitle(QStringLiteral("Central"));resize(560,600);
        refresh_.setEnabled(false);
        deadline_.setSingleShot(true);stop_.setSingleShot(true);
        connect(&refresh_,&QPushButton::clicked,this,[this]{requestRefresh();});
        connect(&deadline_,&QTimer::timeout,this,[this]{fail();});
        connect(&stop_,&QTimer::timeout,this,[this]{
            if(host_.state()!=QProcess::NotRunning)host_.kill();
        });
        connect(&host_,&QProcess::readyReadStandardOutput,this,[this]{readFrames();});
        connect(&host_,&QProcess::errorOccurred,this,[this](QProcess::ProcessError){fail();});
        connect(&host_,qOverload<int,QProcess::ExitStatus>(&QProcess::finished),this,
                [this](int,QProcess::ExitStatus){stop_.stop();fail();enableRefresh();});
        QTimer::singleShot(0,this,[this]{startHost();});
    }
    ~Desktop() override {
        closing_=true;deadline_.stop();stop_.stop();
        QObject::disconnect(&host_,nullptr,this,nullptr);
        panel_.dispose();
        // Only our exact QProcess. No Provider or session restart/termination.
        if(host_.state()!=QProcess::NotRunning) {
            host_.closeWriteChannel();
            if(!host_.waitForFinished(500)) {host_.kill();host_.waitForFinished(500);}
        }
    }
};
}
int main(int argc,char **argv) {
    QApplication app(argc,argv);
    app.setApplicationName(QStringLiteral("Central"));
    app.setOrganizationName(QStringLiteral("SmallThingz"));
    centeral::desktop::Desktop window;window.show();
    return app.exec();
}
