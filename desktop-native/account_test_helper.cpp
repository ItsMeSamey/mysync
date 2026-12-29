// SPDX-License-Identifier: GPL-3.0-only
// Synthetic owned fixture only. Never installed or linked into mysync.
#include <QCoreApplication>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QFile>
#include <QDateTime>
#include <QThread>
#include <cstdio>

int main(int argc,char **argv) {
    QCoreApplication app(argc,argv);
    QFile input;input.open(stdin,QIODevice::ReadOnly);
    auto req=QJsonDocument::fromJson(input.readAll()).object();
    const auto op=req.value("op").toString();
    QFile fixture(QString::fromLocal8Bit(qgetenv("CENTERAL_TEST_LOG")));
    if(!fixture.open(QIODevice::WriteOnly|QIODevice::Append))return 2;
    fixture.write(op.toUtf8()+'\n');fixture.close();
    QJsonObject answer;
    if(op=="status") {
        QThread::msleep(40);
        answer={{"account",QString(64,'a')},{"owner","synthetic-owner"},{"offline",false},{"pairing",true},
            {"devices",QJsonArray{QJsonObject{{"id","local"},{"name","Fixture desktop"},{"platform","linux"},{"local",true}},
                QJsonObject{{"id","one"},{"name","Equal display name"},{"platform","android"},{"local",false}},
                QJsonObject{{"id","two"},{"name","Equal display name"},{"platform","android"},{"local",false}}}},
            {"requests",QJsonArray{QJsonObject{{"id","request-review"},{"name","Pending fixture"},{"platform","android"},{"short","012345"}}}}};
    } else if(req.value("owner")!="synthetic-owner")return 3;
    else if(op=="invite")answer={{"code","owned-test-invite"},{"expires_ms",QDateTime::currentMSecsSinceEpoch()+10000}};
    else if(op=="registrations") {
        if(qgetenv("CENTERAL_TEST_APP_RESPONSE")!="missing") {
            QJsonArray rows;
            rows.append(QJsonObject{{"id","android.only"},{"display_name","Same"},
                {"resources",QJsonArray{QJsonObject{{"display_name","Fixture database"},{"kind","key_value"}}}}});
            rows.append(QJsonObject{{"id","desktop.other"},{"display_name","Same"},
                {"resources",QJsonArray{QJsonObject{{"display_name","Fixture log"},{"kind","append_only_log"}}}}});
            for(int i=0;i<rows.size();++i) {
                auto row=rows[i].toObject();
                row.insert("registration","fixture-"+row["id"].toString());
                rows[i]=row;
            }
            answer.insert("registered_apps",rows);
        }
    }
    else if(op=="removeapp") {
        if(req["id"]!="desktop.other"||req["registration"]!="fixture-desktop.other")return 5;
    }
    else if(op!="rename"&&op!="deny"&&op!="accept"&&op!="revoke")return 4;
    const auto bytes=QJsonDocument(answer).toJson(QJsonDocument::Compact)+'\n';
    std::fwrite(bytes.constData(),1,size_t(bytes.size()),stdout);return 0;
}
