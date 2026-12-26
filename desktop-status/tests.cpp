// SPDX-License-Identifier: Apache-2.0
#define CENTRAL_TESTS
#include "window.hpp"
#include <iostream>
#include <thread>

using namespace central;
#define VERIFY(condition) do { if (!(condition)) { std::cerr<<"Failed at line "<<__LINE__<<std::endl; return 1; } } while(false)

static QJsonObject device(QString id,bool current=false,bool revoked=false) {
    return {{"current",current},{"revoked",revoked},{"id",id},{"name","Device "+id},
            {"platform","Linux"},{"route","direct_local"}};
}
static QJsonObject state(int n,bool ready=true) {
    QJsonArray devices;
    if (ready) devices = {device("self",true),device("phone"),device("old",false,true)};
    return {{"generation","view-"+QString::number(n)},{"snapshot_revision",QString::number(n)},
        {"devices",devices},{"status",ready?"ready":"offline"},{"mail","unavailable"},
        {"pairing",QJsonArray{}},{"can_pair",false},{"can_join",false},
        {"can_create_account",false},{"can_sync",false}};
}
static QByteArray event(QJsonObject data) {
    return QJsonDocument(QJsonObject{{"v",1},{"event","snapshot"},{"snapshot",data}}).toJson(QJsonDocument::Compact);
}
static int child() {
    auto first=event(state(1));
    std::cout<<first.left(20).constData()<<std::flush;
    std::this_thread::sleep_for(std::chrono::milliseconds(40));
    std::cout<<first.mid(20).constData()<<std::endl;
    for (int n=1;n<=3;++n) {
        std::string line;
        VERIFY(std::getline(std::cin,line));
        QJsonObject expected{{"v",1},{"op","snapshot"},{"id",QString::number(n)},
                             {"generation","view-"+QString::number(n)}};
        VERIFY(QJsonDocument::fromJson(QByteArray::fromStdString(line)).object()==expected);
        if (n==3) return 0;
        QJsonObject reply{{"v",1},{"id",QString::number(n)},{"ok",true},{"snapshot",state(n+1,n==2)}};
        std::cout<<QJsonDocument(reply).toJson(QJsonDocument::Compact).constData()<<std::endl;
    }
    return 0;
}
static bool waitFor(std::function<bool()> done) {
    QElapsedTimer timer; timer.start();
    while (!done() && timer.elapsed()<3000) {
        QCoreApplication::processEvents();
        QThread::msleep(5);
    }
    return done();
}
int main(int argc,char **argv) {
    if (argc==2 && QByteArray(argv[1])=="--desktop-stdio-v1") return child();
    QApplication app(argc,argv);
    Session session;
    Snapshot s;
    VERIFY(session.accept(event(state(2)),s) && s.available && s.devices.size()==1);
    VERIFY(!session.accept(event(state(1)),s));
    VERIFY(!session.accept(event(state(2,false)),s));
    VERIFY(!session.accept("{}",s));
    VERIFY(!session.accept(QByteArray(frameLimit+1,' '),s));
    for (auto key: {"can_pair","can_join","can_create_account","can_sync","unknown"}) {
        auto bad=state(3); bad[key]=true;
        VERIFY(!session.accept(event(bad),s));
    }
    for (auto devices: {QJsonArray{device("a")}, QJsonArray{device("a",true,true)},
         QJsonArray{device("a",true),device("a")},QJsonArray{device("a",true),device("b",true)}}) {
        auto bad=state(3); bad["devices"]=devices;
        VERIFY(!session.accept(event(bad),s));
    }
    VERIFY(session.accept(event(state(3,false)),s) && !s.available && s.devices.empty());
    Window w; w.resize(520,480); w.show();
    auto *roster=w.findChild<QListWidget*>("central-devices");
    auto *label=w.findChild<QLabel*>("central-status");
    QPushButton *button=nullptr;
    for (auto *b:w.findChildren<QPushButton*>()) if (b->text()=="Refresh") button=b;
    VERIFY(button && label && roster);
    for (int n=0;n<4;++n) {
        const bool live=n%2==0;
        VERIFY(waitFor([&]{return button->isEnabled() && roster->count()==int(live);}));
        VERIFY(label->text().contains(live?"verified":"unavailable"));
        if(live) VERIFY(roster->item(0)->text().contains("Device phone"));
        for (auto *b:w.findChildren<QPushButton*>()) VERIFY(b==button || !b->isEnabled());
        QCoreApplication::processEvents();
        VERIFY(w.size()==QSize(520,480));
        for (auto *b:w.findChildren<QPushButton*>())
            if (b->isVisible()) VERIFY(w.rect().contains(QRect(b->mapTo(&w,QPoint()),b->size())));
        if (n!=3) button->click();
    }
    button->click();
    VERIFY(waitFor([&]{return roster->count()==1;}));
    w.close();
    std::cout<<"PASS fragmented stdio, exact refresh, offline, reconnect, EOF, restart, invalid authority, roster, controls\n";
}
