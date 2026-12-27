// SPDX-License-Identifier: GPL-3.0-only
#include "status_frame.hpp"
#include <QApplication>
#include <QLabel>
#include <QResizeEvent>
#include <smallthingz/widgets.hpp>
#include <smallthingz/desktop_ui.hpp>
#include <QProcess>
#include <QTimer>
#include <QVBoxLayout>
#include <QWidget>

namespace centeral::desktop {
static QIcon brandIcon() { return QIcon(QStringLiteral(":/centeral/centeral.svg")); }
static void configureApplication(QApplication &app) {
    app.setApplicationName(QStringLiteral("Centeral"));
    app.setApplicationDisplayName(QStringLiteral("Centeral"));
    app.setOrganizationName(QStringLiteral("SmallThingz"));
    app.setDesktopFileName(QStringLiteral("centeral"));
    app.setWindowIcon(brandIcon());
}

// Presentation only: the same accepted snapshot drives both the shared
// device/BetterMail panel and the desktop connection summary. No provider
// command or pairing authority exists here.
class DesktopSurface final : public QWidget {
    smallthingz::central::Panel panel_{
        [](smallthingz::central::Action){ /* read-only host: no mutation dispatch */ },
        nullptr,smallthingz::central::Presentation::ReadOnlyDesktop};
    smallthingz::IconButton refresh_{QStringLiteral("Refresh"),QStringLiteral("view-refresh"),
                                     QStyle::SP_BrowserReload};
    smallthingz::Panel *side_ = nullptr;
    QBoxLayout *body_ = nullptr;
    QHBoxLayout *chromeInner_ = nullptr;
    QVBoxLayout *summaryInner_ = nullptr;
    QLabel *brand_ = nullptr;
    QLabel *title_ = nullptr;
    QLabel *connection_ = nullptr;
    QLabel *summary_ = nullptr;
    QLabel *guidance_ = nullptr;
    bool wide_ = false;

    static QLabel *text(const QString &value, QWidget *owner, bool heading=false) {
        auto *label=new QLabel(value,owner);
        label->setTextFormat(Qt::PlainText);label->setWordWrap(true);
        if(heading){auto font=label->font();font.setBold(true);label->setFont(font);}
        return label;
    }
    void updateDensity() {
        if(!chromeInner_||!summaryInner_||!brand_||!title_)return;
        const int gap=qMax(4,smallthingz::spacing(*this));
        // Inner layouts intentionally remain independent of shared Panel's
        // own live FontChange/StyleChange margin adjustment.
        chromeInner_->setContentsMargins(2*gap,gap,2*gap,gap);
        chromeInner_->setSpacing(2*gap);
        summaryInner_->setContentsMargins(2*gap,2*gap,2*gap,2*gap);
        summaryInner_->setSpacing(gap);
        auto titleFont=font();titleFont.setBold(true);
        if(titleFont.pointSizeF()>0)titleFont.setPointSizeF(titleFont.pointSizeF()+4);
        else titleFont.setPixelSize(qMax(16,titleFont.pixelSize()+5));
        if(title_->font()!=titleFont)title_->setFont(titleFont);
        const int side=qMax(32,2*fontMetrics().height());
        brand_->setPixmap(brandIcon().pixmap(QSize(side,side)));
    }
    void arrange() {
        const bool wide=width()>=700;
        if(wide==wide_)return;
        wide_=wide;
        side_->setMinimumWidth(wide?210:0);
        side_->setMaximumWidth(wide?280:QWIDGETSIZE_MAX);
        side_->setSizePolicy(QSizePolicy::Preferred,wide?QSizePolicy::Expanding:QSizePolicy::Minimum);
        body_->setDirection(wide?QBoxLayout::LeftToRight:QBoxLayout::TopToBottom);
    }
protected:
    void resizeEvent(QResizeEvent *event) override {
        QWidget::resizeEvent(event);arrange();
    }
    void changeEvent(QEvent *event) override {
        QWidget::changeEvent(event);
        if(event->type()==QEvent::FontChange||event->type()==QEvent::StyleChange)updateDensity();
    }
public:
    explicit DesktopSurface(QWidget *parent=nullptr):QWidget(parent) {
        auto *root=new QVBoxLayout(this);root->setContentsMargins(0,0,0,0);
        root->setSpacing(1);
        auto *chrome=new smallthingz::Panel(smallthingz::Surface::Chrome,this,QBoxLayout::LeftToRight);
        chrome->setObjectName(QStringLiteral("centeral-header"));
        auto *inner=new QWidget(chrome);inner->setObjectName(QStringLiteral("centeral-header-inner"));
        chromeInner_=new QHBoxLayout(inner);
        brand_=new QLabel(inner);brand_->setObjectName(QStringLiteral("centeral-brand"));
        brand_->setAccessibleName(QStringLiteral("Centeral"));
        chromeInner_->addWidget(brand_);
        auto *titles=new QWidget(inner);auto *titleLayout=new QVBoxLayout(titles);
        titleLayout->setContentsMargins(0,0,0,0);titleLayout->setSpacing(1);
        title_=text(QStringLiteral("Centeral"),titles,true);
        title_->setObjectName(QStringLiteral("centeral-title"));
        titleLayout->addWidget(title_);
        titleLayout->addWidget(text(QStringLiteral("Devices and app synchronization"),titles));
        chromeInner_->addWidget(titles,1);
        refresh_.setObjectName(QStringLiteral("centeral-refresh"));
        refresh_.setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
        refresh_.setAccessibleName(QStringLiteral("Refresh linked devices"));
        refresh_.setToolTip(QStringLiteral("Refresh linked device status"));
        refresh_.setShortcut(QKeySequence::Refresh);
        chromeInner_->addWidget(&refresh_,0,Qt::AlignVCenter);
        chrome->box()->addWidget(inner);
        root->addWidget(chrome);
        auto *shell=new QWidget(this);body_=new QBoxLayout(QBoxLayout::TopToBottom,shell);
        body_->setContentsMargins(0,0,0,0);body_->setSpacing(1);
        side_=new smallthingz::Panel(smallthingz::Surface::Side,shell);
        side_->setObjectName(QStringLiteral("centeral-connection"));
        side_->setSizePolicy(QSizePolicy::Preferred,QSizePolicy::Minimum);
        // Keep the summary grouped at the top in a desktop-height rail;
        // do not distribute four short labels across the unused height.
        auto *group=new QWidget(side_);group->setObjectName(QStringLiteral("centeral-connection-inner"));
        summaryInner_=new QVBoxLayout(group);
        summaryInner_->addWidget(text(QStringLiteral("Connection"),group,true));
        connection_=text({},group,true);connection_->setObjectName(QStringLiteral("centeral-connection-state"));
        summary_=text({},group);summary_->setObjectName(QStringLiteral("centeral-connection-summary"));
        guidance_=text({},group);guidance_->setObjectName(QStringLiteral("centeral-next-step"));
        for(auto *label:{connection_,summary_,guidance_}) {
            label->setSizePolicy(QSizePolicy::Preferred,QSizePolicy::Maximum);
            summaryInner_->addWidget(label);
        }
        side_->box()->addWidget(group);side_->box()->addStretch(1);
        auto *content=new smallthingz::Panel(smallthingz::Surface::Content,shell);
        content->setObjectName(QStringLiteral("centeral-content"));
        content->box()->addWidget(&panel_,1);
        body_->addWidget(side_);body_->addWidget(content,1);
        root->addWidget(shell,1);
        updateDensity();offline();arrange();
    }
    QToolButton &refreshButton(){return refresh_;}
    void refreshState(bool enabled,bool pending) {
        refresh_.setEnabled(enabled);
        refresh_.setText(pending?QStringLiteral("Refreshing…"):QStringLiteral("Refresh"));
        refresh_.setAccessibleDescription(pending?QStringLiteral("Status refresh in progress"):QStringLiteral("Read-only device status refresh"));
    }
    void connecting() {
        connection_->setText(QStringLiteral("Connecting to local provider…"));
        summary_->setText(QStringLiteral("Waiting for device status."));
        guidance_->setText(QStringLiteral("Read-only until enrollment is available."));
    }
    void offline() {
        connection_->setText(QStringLiteral("Local provider unavailable"));
        summary_->setText(QStringLiteral("No current device status."));
        guidance_->setText(QStringLiteral("Use Refresh once the local provider is available. Setup and pairing are not available here."));
    }
    bool bind(const Snapshot &snapshot) {
        if(!panel_.bind(snapshot))return false;
        if(!snapshot.available){offline();return true;}
        connection_->setText(QStringLiteral("Local provider connected"));
        summary_->setText(QStringLiteral("%1 device entries in the current snapshot.").arg(snapshot.devices.size()));
        guidance_->setText(QStringLiteral("Read-only until enrollment is available."));
        return true;
    }
    void dispose(){panel_.dispose();}
};

class Desktop final : public QWidget {
    DesktopSurface view_;
    QProcess host_;
    QTimer deadline_, stop_;
    Frames frames_;
    QByteArray line_;
    quint64 nextId_=0, pending_=0;
    bool failed_=false, received_=false, closing_=false;

    void enableRefresh() {
        view_.refreshState(!closing_ && !pending_ &&
            (host_.state()==QProcess::NotRunning || (!failed_ && received_)), pending_!=0);
    }
    void retire() {
        Snapshot view;
        frames_.retire(view);
        if(view.serial) view_.bind(view);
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
        failed_=false;retire();view_.connecting();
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
           (result==Frames::Outcome::Accepted && !view_.bind(view))) {fail();return;}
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
    Desktop() {
        auto layout=new QVBoxLayout(this);layout->setContentsMargins(0,0,0,0);
        layout->addWidget(&view_,1);
        setWindowTitle(QStringLiteral("Centeral"));setWindowIcon(brandIcon());
        setMinimumSize(440,520);resize(900,620);
        view_.refreshState(false,false);
        deadline_.setSingleShot(true);stop_.setSingleShot(true);
        connect(&view_.refreshButton(),&QToolButton::clicked,this,[this]{requestRefresh();});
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
        view_.dispose();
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
    centeral::desktop::configureApplication(app);
    smallthingz::DesktopUi desktopUi(app);
    centeral::desktop::Desktop window;window.show();
    return app.exec();
}
