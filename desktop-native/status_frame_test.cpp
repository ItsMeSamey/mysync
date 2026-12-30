// SPDX-License-Identifier: MIT
#include "status_frame.hpp"
#include <QCoreApplication>
#include <cstdio>
#include <cstdlib>
using namespace centeral::desktop;
static void require(bool ok) { if(!ok) std::abort(); }
static QJsonObject make(const char *generation,const char *rev,bool ready) {
    QJsonArray rows;
    if(ready) {
        rows.append(QJsonObject{{"id",QString(64,'a')},{"name","Synthetic current"},{"platform","Linux"},
                     {"current",true},{"revoked",false},{"route","linked"},{"sync","unknown"}});
        rows.append(QJsonObject{{"id",QString(64,'b')},{"name","Synthetic other"},{"platform","Android"},
                     {"current",false},{"revoked",false},{"route","direct_local"},{"sync","incompatible"}});
    }
    return {{"generation",generation},{"snapshot_revision",rev},{"status",ready?"ready":"offline"},
            {"devices",rows},{"pairing",QJsonArray{}},{"mail","unavailable"},{"can_pair",false},
            {"can_create_account",false},{"can_join",false},{"can_sync",false}};
}
int main(int argc,char **argv) {
    QCoreApplication app(argc,argv);
    Frames stream; Snapshot s;
    auto accepted=Frames::Outcome::Accepted, duplicate=Frames::Outcome::Duplicate, failed=Frames::Outcome::Failed;
    auto offline=make("view-1","1",false), live=make("view-2","2",true);
    require(stream.apply(offline,s)==accepted && !s.available && s.serial==1);
    require(stream.apply(live,s)==accepted && s.available && s.serial==2 && s.owner.epoch==1 &&
            s.devices.size()==2 && !s.canPair && !s.canUnlink && !s.canChangeMail && !s.mailEnabled);
    require(s.devices[1].status==QStringLiteral("Direct local · Update MySync"));
    require(stream.apply(live,s)==duplicate);
    auto update=make("view-2","3",true);
    require(stream.apply(update,s)==accepted && s.owner.epoch==1 && s.actionRevision==3);
    require(stream.apply(make("view-1","4",true),s)==failed); // stale owner
    require(stream.apply(make("view-2","4",false),s)==failed); // inconsistent same generation
    auto altered=update;altered["can_sync"]=true;
    require(stream.apply(altered,s)==failed); // cannot promote host capability
    altered=update;altered["snapshot_revision"]="03";
    require(!decode(altered));
    altered=update;altered["snapshot_revision"]="18446744073709551616";
    require(!decode(altered));
    altered=update;altered["extra"]=true;
    require(!decode(altered));
    altered=update;auto rows=altered["devices"].toArray();rows.append(rows.at(0));altered["devices"]=rows;
    require(!decode(altered));
    auto invalid_sync=update;auto sync_rows=invalid_sync["devices"].toArray();
    auto sync_peer=sync_rows.at(1).toObject();sync_peer["sync"]="synced";sync_rows[1]=sync_peer;invalid_sync["devices"]=sync_rows;
    require(!decode(invalid_sync));
    auto missing_sync=update;sync_peer.remove("sync");sync_rows[1]=sync_peer;missing_sync["devices"]=sync_rows;
    require(!decode(missing_sync));
    auto fresh=update;sync_peer["sync"]="current";sync_rows[1]=sync_peer;fresh["devices"]=sync_rows;
    auto covered=decode(fresh);require(covered&&covered->view.devices[1].status==QStringLiteral("Direct local · Inventory last reconciled"));
    require(stream.apply(make("view-3","4",false),s)==accepted && !s.available && s.serial==4);
    require(stream.apply(make("view-4","5",true),s)==accepted && s.owner.epoch==2 && s.serial==5);
    stream.retire(s);require(!s.available && s.serial==6);
    require(stream.apply(make("view-1","1",true),s)==accepted && s.owner.epoch==3 && s.serial==7);
    std::puts("CENTRAL_QT_READONLY_FRAME_OWNER_LIFECYCLE_PASS");
}
