// SPDX-License-Identifier: MIT
// Actual native widgets + exact frame decoder, generated synthetic snapshots only.
#define main centeral_native_product_main
#include "main.cpp"
#undef main
#include <QImage>
#include <QBuffer>
#include <QFileInfo>
#include <QFontInfo>
#include <QElapsedTimer>
#include <QFile>
#include <memory>
#include <sys/stat.h>
#include <unistd.h>
#include <QListWidget>
#include <QScreen>
#include <cstdio>

using namespace centeral::desktop;
static QJsonObject snapshot(bool ready, int revision) {
    QJsonArray devices;
    if(ready) {
        devices.append(QJsonObject{{"id","fixture-desktop"},{"name","Fixture desktop"},
            {"platform","linux"},{"current",true},{"revoked",false},{"route","direct_local"},{"sync","unknown"}});
        devices.append(QJsonObject{{"id","fixture-android"},{"name","Fixture Android"},
            {"platform","android"},{"current",false},{"revoked",false},{"route","relay"},{"sync","incompatible"}});
    }
    return {{"generation",ready?"view-2":(revision==1?"view-1":"view-3")},
            {"snapshot_revision",QString::number(revision)},{"status",ready?"ready":"offline"},
            {"devices",devices},{"pairing",QJsonArray{}},{"mail","unavailable"},
            {"can_pair",false},{"can_create_account",false},{"can_join",false},{"can_sync",false}};
}
static QRect bounds(QWidget &root, QWidget &part) {
    return QRect(part.mapTo(&root,QPoint{}),part.size());
}
static bool layoutOk(DesktopSurface &view, bool wide) {
    auto *header=view.findChild<QWidget*>("centeral-header");
    auto *side=view.findChild<QWidget*>("centeral-connection");
    auto *content=view.findChild<QWidget*>("centeral-content");
    if(!header||!side||!content||!header->isVisible()||!side->isVisible()||!content->isVisible())return false;
    const QRect h=bounds(view,*header),s=bounds(view,*side),c=bounds(view,*content);
    if(!view.rect().contains(h)||!view.rect().contains(s)||!view.rect().contains(c)
        ||h.intersects(s)||h.intersects(c)||s.intersects(c)||s.width()<100||c.width()<200||c.height()<150)return false;
    if(wide){if(s.right()>=c.left()||qAbs(s.top()-c.top())>2)return false;}
    else if(s.bottom()>=c.top()||qAbs(s.left()-c.left())>2)return false;
    auto *state=view.findChild<QLabel*>("centeral-connection-state");
    auto *summary=view.findChild<QLabel*>("centeral-connection-summary");
    auto *guidance=view.findChild<QLabel*>("centeral-next-step");
    if(!state||!summary||!guidance)return false;
    const auto sr=bounds(view,*state),mr=bounds(view,*summary),gr=bounds(view,*guidance);
    if(sr.top()-s.top()>60||mr.top()-sr.bottom()>16||gr.top()-mr.bottom()>16)return false;
    const auto capture=view.grab();
    if(capture.isNull()||capture.width()<view.width()||capture.height()<view.height())return false;
    const auto image=capture.toImage();
    // Actual composited private pixels, not a fabricated image. At least
    // multiple visible colors in the native layout across the header/body.
    QSet<QRgb> colors;
    for(int y=0;y<image.height();y+=qMax(1,image.height()/32))
        for(int x=0;x<image.width();x+=qMax(1,image.width()/32))
            colors.insert(image.pixel(x,y));
    return colors.size()>=4;
}
// Optional only for the guarded offscreen fixture, never normal CTest or
// a live user window. Bound geometry, encoded size, exact private path and
// exclusive create; preserve failure evidence rather than overwrite.
static bool saveCapture(DesktopSurface &view,const QString &name) {
    const auto dir=qEnvironmentVariable("CENTERAL_NATIVE_TEST_CAPTURE_DIR");
    if(dir.isEmpty())return true;
    if(dir!="/work/out"||qEnvironmentVariable("QT_QPA_PLATFORM")!="offscreen"
        ||qEnvironmentVariable("HOME")!="/work/fixture-home"
        ||qEnvironmentVariable("CENTERAL_NATIVE_TEST_PRIVATE_HOST")!="synthetic-v1")return false;
    const auto image=view.grab();
    const auto scale=qRound(view.devicePixelRatioF());
    if((scale!=1&&scale!=2)||image.isNull()||image.width()>1800||image.height()>1400)return false;
    QByteArray encoded;QBuffer buffer(&encoded);
    if(!buffer.open(QIODevice::WriteOnly)||!image.save(&buffer,"PNG")||encoded.isEmpty()||encoded.size()>4*1024*1024)return false;
    const auto theme=qEnvironmentVariable("CENTERAL_NATIVE_TEST_THEME");
    if(theme!="light"&&theme!="dark")return false;
    QFile file(QStringLiteral("%1/centeral-%2-%3-%4x.png").arg(dir,theme,name).arg(scale));
    if(!file.open(QIODevice::WriteOnly|QIODevice::NewOnly))return false;
    return file.write(encoded)==encoded.size()&&file.flush();
}
static bool brandOk() {
    const QImage icon=brandIcon().pixmap(QSize(108,108)).toImage();
    if(icon.isNull()||icon.width()<108||icon.height()<108)return false;
    const auto pixel=[&](int x,int y){return icon.pixelColor(x*icon.width()/108,y*icon.height()/108);};
    return pixel(8,8)==QColor("#151D20")&&pixel(29,34)==QColor("#78D7C2")
        &&pixel(36,42)==QColor("#151D20");
}
static std::optional<QList<qint64>> children() {
    QFile f(QStringLiteral("/proc/self/task/%1/children").arg(qlonglong(::getpid())));
    if(!f.open(QIODevice::ReadOnly)) return {};
    const auto raw=f.read(4097);
    if(f.error()!=QFileDevice::NoError||raw.size()>4096)return {};
    QList<qint64> result;
    if(raw.simplified().isEmpty())return result;
    for(const auto &word:raw.simplified().split(' ')) {
        bool ok=false; auto pid=word.toLongLong(&ok);
        if(!ok||pid<=0||result.contains(pid))return {};
        result.append(pid);
    }
    return result;
}
static bool exactHost(qint64 pid) {
    // Only PID from this fixture's own direct-child kernel list.
    QFile f(QStringLiteral("/proc/%1/cmdline").arg(pid));
    if(!f.open(QIODevice::ReadOnly))return false;
    const auto cmd=f.read(4096).split('\0');
    if(cmd.size()!=3 || cmd[0]!="/usr/bin/centeral-ui-host" ||
       cmd[1]!="--desktop-stdio-v1" || !cmd[2].isEmpty()) return false;
    struct stat own{},expected{};
    const auto exe=QStringLiteral("/proc/%1/exe").arg(pid).toLocal8Bit();
    return ::stat(exe.constData(),&own)==0 && ::stat("/usr/bin/centeral-ui-host",&expected)==0 &&
           own.st_dev==expected.st_dev && own.st_ino==expected.st_ino;
}
static int hostLifecycle(QApplication &app) {
    app.setQuitOnLastWindowClosed(false);
    auto desktop=std::make_unique<Desktop>();
    if(desktop->windowTitle()!="MySync"||desktop->windowIcon().isNull())return 20;
    desktop->show();
    auto *status=desktop->findChild<QLabel*>("central-status");
    auto *refresh=desktop->findChild<QToolButton*>("centeral-refresh");
    auto *connection=desktop->findChild<QLabel*>("centeral-connection-state");
    if(!status||!refresh||!connection)return 3;
    QElapsedTimer elapsed;elapsed.start();
    QTimer timer;timer.setInterval(25);
    qint64 child=0;int phase=0;
    QObject::connect(&timer,&QTimer::timeout,&app,[&] {
        if(elapsed.elapsed()>10000){timer.stop();desktop.reset();app.exit(4);return;}
        const auto ownChildren=children();
        if(!ownChildren){timer.stop();desktop.reset();app.exit(14);return;}
        const auto &ids=*ownChildren;
        if(phase==0) {
            // Enabled while the exact host is running requires a real accepted
            // snapshot in Desktop, not merely an initially unavailable label.
            if(ids.size()!=1 || !exactHost(ids.front()) || !refresh->isEnabled())return;
            if(!status->text().contains("Provider unavailable")||!connection->text().contains("unavailable")) {
                timer.stop();desktop.reset();app.exit(5);return;
            }
            child=ids.front(); refresh->click();
            if(refresh->isEnabled()){timer.stop();desktop.reset();app.exit(6);return;}
            phase=1;return;
        }
        if(phase==1) {
            if(ids.size()!=1 || ids.front()!=child || !exactHost(child)) {
                timer.stop();desktop.reset();app.exit(7);return;
            }
            if(!refresh->isEnabled())return;
            if(!status->text().contains("Provider unavailable")||!connection->text().contains("unavailable")) {
                timer.stop();desktop.reset();app.exit(8);return;
            }
            timer.stop();
            desktop->close();desktop.reset(); // exact production destructor
            const auto remaining=children();
            // Unreadable /proc is not evidence of child retirement; an
            // unexpected different own child is also a fixture failure.
            if(!remaining||!remaining->isEmpty()){app.exit(9);return;}
            std::puts("CENTERAL_CURRENT_QT_HOST_OFFLINE_REFRESH_RETIRE_PASS");
            app.exit(0);
        }
    });
    timer.start();return app.exec();
}

int main(int argc,char **argv) {
    QApplication app(argc,argv);
    configureApplication(app);
    smallthingz::DesktopUi desktopUi(app);
    const auto theme=qEnvironmentVariable("CENTERAL_NATIVE_TEST_THEME");
    if(!theme.isEmpty()) {
        if(qEnvironmentVariable("CENTERAL_NATIVE_TEST_PRIVATE_HOST")!="synthetic-v1"
            ||qEnvironmentVariable("QT_QPA_PLATFORM")!="offscreen"
            ||qEnvironmentVariable("HOME")!="/work/fixture-home")return 20;
        if(theme=="light")desktopUi.setThemeMode(smallthingz::ThemeMode::Light);
        else if(theme=="dark")desktopUi.setThemeMode(smallthingz::ThemeMode::Dark);
        else return 20;
    }
    // Test-only explicit mode for the exact isolated, reviewed host lane.
    // Ordinary CTest never invokes it against an installed user's service.
    if(argc==2&&QByteArray(argv[1])=="--host-lifecycle") {
        if(qEnvironmentVariable("CENTERAL_NATIVE_TEST_PRIVATE_HOST")!="synthetic-v1"
            ||qEnvironmentVariable("QT_QPA_PLATFORM")!="offscreen"
            ||qEnvironmentVariable("HOME")!="/work/fixture-home"
            ||qEnvironmentVariable("XDG_RUNTIME_DIR")!="/work/fixture-runtime"
            ||qEnvironmentVariable("XDG_CONFIG_HOME")!="/work/fixture-home/config"
            ||qEnvironmentVariable("XDG_DATA_HOME")!="/work/fixture-home/data")return 20;
        return hostLifecycle(app);
    }
    if(argc!=1)return 20;
    // No hard-coded font in product; verify the stock system font path is
    // actually proportional in this private normal-font visual fixture.
    if(!theme.isEmpty()&&QFontInfo(app.font()).fixedPitch())return 21;
    if(app.applicationName()!="Centeral"||app.applicationDisplayName()!="MySync"
        ||app.desktopFileName()!="centeral"||app.windowIcon().isNull()||!brandOk())return 2;
    DesktopSurface view;view.resize(900,620);view.show();app.processEvents();
    auto *title=view.findChild<QLabel*>("centeral-title");
    auto *connection=view.findChild<QLabel*>("centeral-connection-state");
    auto *summary=view.findChild<QLabel*>("centeral-connection-summary");
    auto *roster=view.findChild<QListWidget*>("central-devices");
    auto *mail=view.findChild<QLabel*>("central-mail-status");
    auto *refresh=view.findChild<QToolButton*>("centeral-refresh");
    if(!title||title->text()!="MySync"||!connection||!summary||!roster||!mail||!refresh
        ||refresh->icon().isNull()||refresh->accessibleName()!="Refresh linked devices")return 3;
    Frames frames;Snapshot s;
    view.connecting();
    if(!connection->text().contains("Connecting"))return 4;
    if(frames.apply(snapshot(false,1),s)!=Frames::Outcome::Accepted||!view.bind(s)
        ||!connection->text().contains("unavailable")||roster->count()!=0)return 5;
    view.refreshState(false,true);
    if(refresh->isEnabled()||!refresh->accessibleDescription().contains("progress"))return 6;
    view.refreshState(true,false);
    if(!refresh->isEnabled()||refresh->text()!="Refresh")return 7;
    if(frames.apply(snapshot(true,2),s)!=Frames::Outcome::Accepted||!view.bind(s)
        ||connection->text()!="Local provider connected"||!summary->text().contains("2 device entries")
        ||roster->count()!=2||!mail->text().contains("unavailable"))return 8;
    if(!view.findChildren<QPushButton*>().isEmpty()||roster->frameShape()!=QFrame::NoFrame)return 9;
    auto *mailCard=view.findChild<QWidget*>("central-mail-card");
    app.processEvents();
    if(!mailCard||!mailCard->isVisible()||roster->height()>2*roster->sizeHintForRow(0)+4
        ||bounds(view,*mailCard).top()<=bounds(view,*roster).bottom())return 9;
    if(roster->item(0)->data(smallthingz::central::DeviceRowDelegate::NameRole).toString()!="Fixture desktop"
        ||roster->item(1)->data(smallthingz::central::DeviceRowDelegate::StatusRole).toString()!="Relay · Update MySync")return 9;
    if(view.size()!=QSize(900,620)||!layoutOk(view,true)||!saveCapture(view,QStringLiteral("wide-ready")))return 10;
    // The outer shared semantic surfaces update their own spacing on live
    // font/style changes; our nested groups must retain proportional density.
    auto *headerInner=view.findChild<QWidget*>("centeral-header-inner");
    auto *summaryInner=view.findChild<QWidget*>("centeral-connection-inner");
    if(!headerInner||!summaryInner)return 22;
    const auto originalFont=view.font();auto larger=originalFont;
    if(larger.pointSizeF()>0)larger.setPointSizeF(larger.pointSizeF()+4);
    else larger.setPixelSize(qMax(16,larger.pixelSize()+4));
    view.setFont(larger);QEvent styleChanged(QEvent::StyleChange);QApplication::sendEvent(&view,&styleChanged);
    app.processEvents();
    const int largerGap=qMax(4,smallthingz::spacing(view));
    if(headerInner->layout()->contentsMargins()!=QMargins(2*largerGap,largerGap,2*largerGap,largerGap)
        ||headerInner->layout()->spacing()!=2*largerGap
        ||summaryInner->layout()->contentsMargins()!=QMargins(2*largerGap,2*largerGap,2*largerGap,2*largerGap)
        ||summaryInner->layout()->spacing()!=largerGap||!layoutOk(view,true))return 22;
    view.setFont(originalFont);QApplication::sendEvent(&view,&styleChanged);app.processEvents();
    const int gap=qMax(4,smallthingz::spacing(view));
    if(headerInner->layout()->contentsMargins()!=QMargins(2*gap,gap,2*gap,gap)
        ||summaryInner->layout()->spacing()!=gap)return 22;
    view.resize(440,520);app.processEvents();
    if(view.size()!=QSize(440,520)||!layoutOk(view,false)||roster->count()!=2
        ||!saveCapture(view,QStringLiteral("minimum-ready")))return 11;
    if(frames.apply(snapshot(false,3),s)!=Frames::Outcome::Accepted||!view.bind(s)
        ||roster->count()!=0||!connection->text().contains("unavailable"))return 12;
    app.processEvents();
    if(!layoutOk(view,false)||!saveCapture(view,QStringLiteral("minimum-offline")))return 13;
    std::printf("CENTERAL_DESKTOP_BRAND_LAYOUT_OFFLINE_READY_PASS dpr=%.1f wide=900x620 minimum=440x520 theme=%s fixedPitch=%d\n",
        view.devicePixelRatioF(),theme.isEmpty()?"system":theme.toLocal8Bit().constData(),int(QFontInfo(app.font()).fixedPitch()));
    return 0;
}
