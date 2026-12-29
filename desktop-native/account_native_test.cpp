// SPDX-License-Identifier: MIT
#define main centeral_entry_for_test
#include "account.cpp"
#undef main
#include <QTest>
#include <QTemporaryDir>
#include <QFile>
#include <QImage>
#include <iostream>

static bool waitUntil(const std::function<bool()> &condition,int ms=4000) {
    QElapsedTimer time;time.start();
    while(!condition()&&time.elapsed()<ms)QTest::qWait(10);
    return condition();
}
static void require(bool yes,const char *label) {
    if(!yes){std::cerr<<"FAIL "<<label<<'\n';std::exit(1);}
}
static QAction *action(Account &window,QString text) {
    for(auto *a:window.accountToolbar().actions())if(a->text()==text)return a;
    return nullptr;
}
static int receipt(const QString &path,QByteArray op="status") {
    QFile file(path);if(!file.open(QIODevice::ReadOnly))return 0;
    return file.readAll().split('\n').count(op);
}
int main(int argc,char **argv) {
    QApplication app(argc,argv);app.setApplicationName("Centeral");
    app.setWindowIcon(QIcon(":/centeral/centeral.svg"));
    if(app.arguments().contains("--instance-client")) {
        centeral::desktop::Instance instance;
        return instance.start({})==centeral::desktop::Instance::Result::Activated?0:1;
    }
    const auto fixture=qEnvironmentVariable("CENTERAL_TEST_LOG");
    require(!fixture.isEmpty(),"owned fixture path required");
    DesktopUi ui(app);
    Account window(ui);window.resize(520,480);window.show();
    require(window.windowTitle()=="MySync","desktop title");
    // AccountRoster has no Q_OBJECT; lookup by QObject type then checked static cast.
    auto roster=[&]()->AccountRoster*{
        return dynamic_cast<AccountRoster*>(window.findChild<QTreeWidget*>("centeral-roster"));
    };
    require(waitUntil([&]{return roster()&&roster()->topLevelItemCount()==4&&!window.operationPending();}),"actual desktop helper roster");
    const auto children=window.findChildren<QWidget*>();
    require(std::none_of(children.cbegin(),children.cend(),[](QWidget *widget){return dynamic_cast<Panel*>(widget)!=nullptr;}),"no procedural panels");
    require(!window.windowIcon().isNull()&&window.windowIcon().cacheKey()==app.windowIcon().cacheKey(),"exact application icon");
    auto *brand=dynamic_cast<AccountBrand*>(window.findChild<QWidget*>("centeral-brand"));
    require(brand&&brand->isVisible()&&brand->icon().cacheKey()==app.windowIcon().cacheKey(),"visible exact launcher brand");
    require(roster()->topLevelItem(2)->text(0)==roster()->topLevelItem(3)->text(0),"same-name rows preserved");
    require(!action(window,"Notify all"),"no broadcast action");
    roster()->setCurrentItem(roster()->topLevelItem(1));
    require(!window.findChild<QPushButton*>("centeral-device-actions")->isEnabled(),"cannot remove local device");
    roster()->setCurrentItem(roster()->topLevelItem(3));require(roster()->selectedDevice().id=="two","distinct exact selection");
    QTest::keyClick(&window,Qt::Key_F5);
    require(waitUntil([&]{return receipt(fixture)>=2&&!window.operationPending();}),"F5 actual helper refresh");
    require(roster()->selectedDevice().id=="two","selection survives refresh");
    window.resize(420,300);QTest::qWait(80);
    require(roster()->isVisible()&&roster()->viewport()->width()>100&&roster()->viewport()->height()>80,"narrow native table");
    require(window.findChild<QPushButton*>("centeral-device-actions")->isVisible(),"narrow actionable row");
    const auto *bar=window.findChild<QToolBar*>("centeral-toolbar");
    require(bar&&bar->isVisible(),"native toolbar");
    QToolButton *settings=nullptr;
    settings=nullptr;for(auto *button:window.findChildren<QToolButton*>())if(button->accessibleName()=="Settings")settings=button;
    require(settings&&settings->isVisible()&&settings->isEnabled(),"settings toolbar action");
    int clicks=0;QObject::connect(settings,&QToolButton::clicked,&window,[&]{++clicks;});
    QTest::mouseClick(settings,Qt::LeftButton);
    QComboBox *appearance=nullptr;const bool shown=waitUntil([&]{appearance=window.findChild<QComboBox*>("centeral-appearance");return appearance&&appearance->isVisible();});
    if(!shown)std::cerr<<"settings-clicks="<<clicks<<" settings-enabled="<<settings->isEnabled()<<" settings-visible="<<settings->isVisible()<<" appearance="<<(appearance!=nullptr)<<"\n";
    require(shown,"native settings form");
    QTest::keyClick(appearance,Qt::Key_End);QTest::keyClick(appearance,Qt::Key_Enter);
    require(waitUntil([&]{return ui.themeMode()==ThemeMode::Dark;}),"dark appearance selection");
    QTest::keyClick(appearance,Qt::Key_Home);QTest::keyClick(appearance,Qt::Key_Down);QTest::keyClick(appearance,Qt::Key_Enter);
    require(waitUntil([&]{return ui.themeMode()==ThemeMode::Light;}),"light appearance selection");
    QTest::keyClick(&window,Qt::Key_Escape);
    require(waitUntil([&]{return roster()->isVisible();}),"keyboard back");
    auto *invite=action(window,"Invite device");require(invite&&invite->isEnabled(),"invite action");invite->trigger();
    require(waitUntil([&]{return receipt(fixture,"invite")==1&&!window.operationPending()&&!roster()->isVisible();}),"native invite detail from helper");
    QTest::keyClick(&window,Qt::Key_Escape);require(waitUntil([&]{return roster()->isVisible();}),"invite back");
    auto *appsAction=action(window,"Apps");require(appsAction&&appsAction->isVisible(),"desktop personal Apps action");
    qputenv("CENTERAL_TEST_APP_RESPONSE","missing");appsAction->trigger();
    require(waitUntil([&]{return receipt(fixture,"registrations")==1&&!window.operationPending();}),"old unsupported inventory helper reply");
    require(roster()->isVisible()&&window.statusBar()->currentMessage().contains("unavailable"),"unavailable is not fake empty app list");
    qunsetenv("CENTERAL_TEST_APP_RESPONSE");appsAction->trigger();
    auto appTree=[&]{return window.findChild<QTreeWidget*>("centeral-personal-apps");};
    require(waitUntil([&]{return appTree()&&appTree()->topLevelItemCount()==2&&!window.operationPending();}),"actual Apps helper metadata");
    require(appTree()->topLevelItem(0)->data(0,Qt::UserRole).toString()=="android.only"&&appTree()->topLevelItem(1)->text(0)=="Same","Android-only and equal display labels retained");
    require(!appTree()->topLevelItem(0)->childCount(),"flat app list");
    auto *remove=window.findChild<QPushButton*>("centeral-remove-app");
    appTree()->setCurrentItem(appTree()->topLevelItem(1));
    require(remove&&remove->isEnabled(),"app removal available for exact selection");
    for(auto decision:{QMessageBox::No,QMessageBox::Yes}) {
        QTimer::singleShot(0,[decision]{
            auto *dialog=qobject_cast<QMessageBox*>(qApp->activeModalWidget());
            require(dialog&&dialog->text().contains("desktop.other"),"exact selected registration in confirmation");
            dialog->button(decision)->click();
        });
        remove->click();
        if(decision==QMessageBox::No)require(!receipt(fixture,"removeapp"),"cancel preserves registration");
    }
    require(waitUntil([&]{return receipt(fixture,"removeapp")==1&&receipt(fixture,"registrations")==3&&!window.operationPending();}),"one confirmed removal and one refresh");
    // The offscreen platform does not restore activation after a modal dialog closes.
    window.activateWindow();
    require(waitUntil([&]{return window.isActiveWindow();}),"account window active after modal");
    QTest::keyClick(&window,Qt::Key_Escape);require(waitUntil([&]{return roster()->isVisible();}),"Apps keyboard back");
    window.close();
    std::cout<<"Native account roster, no grain, duplicate names, owner selection, F5, narrow view, light/dark, invite/back PASS\n";
    // Exercise real bounded interprocess token forwarding and acknowledgement.
    {
    centeral::desktop::Instance owner;QByteArray token;int count=0;
    require(owner.start([&](const QByteArray &value){token=value;++count;})==centeral::desktop::Instance::Result::Primary,"new instance authority");
    for(int i=0;i<3;++i) {
        QProcess peer;auto env=QProcessEnvironment::systemEnvironment();env.insert("XDG_ACTIVATION_TOKEN","owned-fixture-token");peer.setProcessEnvironment(env);
        peer.start(QCoreApplication::applicationFilePath(),{"--instance-client"});
        require(waitUntil([&]{return peer.state()==QProcess::NotRunning;}),"second instance terminates");
        require(peer.exitCode()==0&&peer.exitStatus()==QProcess::NormalExit&&count==i+1&&token=="owned-fixture-token","one owner token activation acknowledgement");
    }
    std::cout<<"Three separate launch processes forwarded exact activation and exited PASS\n";
    }
    const auto product=QCoreApplication::applicationDirPath()+"/mysync-account-test-ui";
    const int initial=receipt(fixture);
    QProcess primary;primary.start(product,QStringList{});
    require(waitUntil([&]{return receipt(fixture)==initial+1&&primary.state()==QProcess::Running;}),"isolated Qt account fixture first launch starts helper once");
    for(int i=0;i<3;++i){QProcess again;again.start(product,QStringList{});
        require(waitUntil([&]{return again.state()==QProcess::NotRunning;}),"actual repeated launcher exits");
        require(again.exitCode()==0&&receipt(fixture)==initial+1&&primary.state()==QProcess::Running,"actual singleton no duplicate helper/window owner");}
    primary.kill();require(primary.waitForFinished(3000),"owned abrupt process exit");
    QProcess recovered;recovered.start(product,QStringList{});
    require(waitUntil([&]{return receipt(fixture)==initial+2&&recovered.state()==QProcess::Running;}),"stale lock/socket cold reopen");
    recovered.terminate();if(!recovered.waitForFinished(3000)){recovered.kill();recovered.waitForFinished(3000);}
    std::cout<<"Isolated Qt account fixture repeated launcher and stale crash recovery PASS\n";
}
