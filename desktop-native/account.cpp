// SPDX-License-Identifier: GPL-3.0-only
#include <algorithm>
#include <smallthingz/desktop_ui.hpp>
#include <smallthingz/widgets.hpp>
#include <smallthingz/properties.hpp>

using namespace smallthingz;

static QLabel *label(QString text, bool bold = false, int scale = 100)
{
    auto view = new QLabel;
    view->setTextFormat(Qt::PlainText);
    view->setTextInteractionFlags(Qt::NoTextInteraction);
    view->setText(text);
    auto font = view->font();
    font.setBold(bold);
    if (font.pointSizeF() > 0) font.setPointSizeF(font.pointSizeF() * scale / 100);
    else font.setPixelSize(font.pixelSize() * scale / 100);
    view->setFont(font);
    return view;
}

template<class Action>
static void button(QBoxLayout *row, QString text, Action action)
{
    auto b = new QPushButton(text);
    b->setProperty("smallthingzPrimary", text=="Invite device" || text=="Approve" || text=="Check requests");
    QObject::connect(b, &QPushButton::clicked, b, action);
    row->addWidget(b);
}

class Account : public QWidget {
    DesktopUi &desktop;
    QSettings prefs{QSettings::IniFormat, QSettings::UserScope, "centeral", "desktop"};
    IconButton preferences{"Settings", "preferences-system", QStyle::SP_FileDialogDetailedView};
    QScrollArea content, options;
    IconButton back{"Back","go-previous",QStyle::SP_ArrowBack};
    IconButton refresh{"Refresh", "view-refresh", QStyle::SP_BrowserReload};
    Panel progress{Surface::Content};
    QLabel prompt;
    Panel *header = nullptr;
    int columnWidth() const { return qMax(520, fontMetrics().averageCharWidth()*85); }
    QString owner, currentAccount;

    void busy(QString instruction = {})
    {
        header->setEnabled(false);
        content.hide();
        prompt.setText(instruction);
        prompt.setVisible(!instruction.isEmpty());
        progress.show();
    }

    void ready()
    {
        progress.hide();
        content.show();
        header->setEnabled(true);
    }

    void notifyDevice(const QString &target)
    {
        busy();
        auto process = new QProcess(this);
        auto timeout = new QTimer(process);
        timeout->setSingleShot(true);
        connect(timeout, &QTimer::timeout, process, &QProcess::kill);
        connect(process, &QProcess::errorOccurred, this, [=](QProcess::ProcessError error){
            if (error != QProcess::FailedToStart) return;
            process->deleteLater();
            ready();
            QMessageBox::warning(this, "Notify devices", "Could not start notifications.");
        });
        connect(process, &QProcess::finished, this, [=](int code, QProcess::ExitStatus status) {
            timeout->stop();
            process->deleteLater();
            ready();
            if (code || status != QProcess::NormalExit)
                QMessageBox::warning(this, "Notify devices", "Could not reach every device.");
        });
        timeout->start(30000);
        process->start(QCoreApplication::applicationDirPath() + "/centeral-passwords",
                       {"--notify", currentAccount, target});
    }

    int startupChecks = 0;

    QBoxLayout *detailPage(int width)
    {
        auto page = new Panel(Surface::Content);
        auto box = new QWidget;
        box->setMaximumWidth(fontMetrics().averageCharWidth()*width);
        auto body = new QVBoxLayout(box);
        const int gap = spacing(*this);
        body->setContentsMargins(4*gap,4*gap,4*gap,4*gap);
        body->setSpacing(3*gap);
        auto columns = new QHBoxLayout;
        columns->addStretch();
        columns->addWidget(box,100);
        columns->addStretch();
        page->box()->addStretch();
        page->box()->addLayout(columns);
        page->box()->addStretch();
        scrollContent(options,page);
        preferences.hide();
        refresh.hide();
        content.hide();
        back.show();
        header->show();
        options.show();
        back.setFocus();
        return body;
    }

    void invite(QString code, qint64 expires)
    {
        auto body = detailPage(64);
        body->addWidget(label("Invite device",true,165),0,Qt::AlignHCenter);
        body->addWidget(label("Choose Join account on the other device."),0,Qt::AlignHCenter);
        auto box = new Panel(Surface::Side);
        auto secret = label(std::move(code));
        auto fixed = QFontDatabase::systemFont(QFontDatabase::FixedFont);
        fixed.setBold(true);
        fixed.setPixelSize(fontMetrics().height());
        secret->setFont(fixed);
        secret->setAlignment(Qt::AlignCenter);
        secret->setMargin(spacing(*this)*4);
        box->box()->addWidget(secret);
        body->addWidget(box);
        auto row = new QHBoxLayout;
        auto remaining = label("");
        row->addWidget(remaining,1);
        button(row,"Check requests",[this]{ closeSettings(); status(); });
        body->addLayout(row);
        auto clock = new QTimer(box);
        QDeadlineTimer limit(std::clamp<qint64>(expires - QDateTime::currentMSecsSinceEpoch(), 0, 300000));
        auto tick = [=]{
            auto ms = qMin(limit.remainingTime(), expires - QDateTime::currentMSecsSinceEpoch());
            if (ms <= 0) {
                clock->stop();
                secret->setText("Code expired");
                remaining->hide();
            } else {
                auto seconds = (ms + 999) / 1000;
                remaining->setText(QString("Expires in %1:%2").arg(seconds / 60)
                                   .arg(seconds % 60, 2, 10, QChar('0')));
            }
        };
        connect(clock, &QTimer::timeout, box, tick);
        clock->start(1000);
        tick();
    }

    void join()
    {
        auto body = detailPage(58);
        body->addWidget(label("Join account",true,165));
        auto field = [&](QString title, QString value){
            auto panel = new Panel(Surface::Side, nullptr, QBoxLayout::LeftToRight);
            auto edit = new QLineEdit(value);
            edit->setAccessibleName(title);
            edit->setFrame(false);
            edit->setMinimumHeight(fontMetrics().height()*2);
            edit->setTextMargins(6,0,6,0);
            auto caption = label(title,true);
            caption->setBuddy(edit);
            auto group = new QVBoxLayout;
            group->setSpacing(spacing(*this));
            group->addWidget(caption);
            panel->box()->addWidget(edit);
            group->addWidget(panel);
            body->addLayout(group);
            return edit;
        };
        auto name = field("Device name", QSysInfo::machineHostName());
        auto code = field("Invite code", {});
        code->setEchoMode(QLineEdit::Password);
        code->setInputMethodHints(Qt::ImhSensitiveData | Qt::ImhNoPredictiveText);
        auto reveal = new IconButton("Show code","view-reveal",QStyle::SP_DialogOpenButton);
        reveal->setCheckable(true);
        code->parentWidget()->layout()->addWidget(reveal);
        auto mask = new QTimer(code);
        mask->setSingleShot(true);
        connect(mask,&QTimer::timeout,reveal,[=]{ reveal->setChecked(false); });
        connect(reveal,&QToolButton::toggled,code,[=](bool visible){
            if (visible) mask->start(10000); else mask->stop();
            code->setEchoMode(visible ? QLineEdit::Normal : QLineEdit::Password);
            reveal->setToolTip(visible ? "Hide code" : "Show code");
            reveal->setAccessibleName(reveal->toolTip());
            reveal->setIcon(systemIcon(*reveal,visible?"view-conceal":"view-reveal",QStyle::SP_DialogOpenButton));
        });
        connect(qApp,&QGuiApplication::applicationStateChanged,code,[reveal](Qt::ApplicationState state){
            if (state != Qt::ApplicationActive) reveal->setChecked(false);
        });
        auto submit = new QPushButton("Join account");
        submit->setProperty("smallthingzPrimary",true);
        submit->setDefault(true);
        body->addWidget(submit);
        auto validate = [=]{ submit->setEnabled(!name->text().trimmed().isEmpty()
                                               && !code->text().trimmed().isEmpty()); };
        for (auto input : {name,code}) {
            connect(input,&QLineEdit::textChanged,submit,validate);
            connect(input,&QLineEdit::returnPressed,submit,&QPushButton::click);
        }
        connect(submit,&QPushButton::clicked,code,[=]{
            QJsonObject request{{"op","join"},{"name",name->text().trimmed()},{"code",code->text().trimmed()}};
            code->clear();
            closeSettings();
            send(request);
        });
        validate();
        code->setFocus();
    }

    bool confirm(QString title, QString text)
    {
        QMessageBox box(QMessageBox::Question, title, {}, QMessageBox::Yes | QMessageBox::No, this);
        box.setTextFormat(Qt::PlainText);
        box.setText(text);
        box.setDefaultButton(QMessageBox::No);
        return box.exec() == QMessageBox::Yes;
    }

    void list(QBoxLayout *body, QJsonArray entries, bool pending)
    {
        if (entries.isEmpty()) return;
        body->addSpacing(spacing(*this));
        auto group = new QVBoxLayout;
        group->setSpacing(2);
        body->addLayout(group);
        for (QJsonValue item : entries) {
            const auto name = item["name"].toString().simplified();
            const auto id = item["id"].toString();
            const bool local = item["local"].toBool();
            auto panel = new Panel(Surface::Side, nullptr, QBoxLayout::LeftToRight);
            auto row = panel->box();
            auto detail = item["platform"].toString().simplified();
            const bool mobile = detail.contains("android",Qt::CaseInsensitive);
            struct DeviceIcon final : QWidget {
                QIcon glyph;
                void paintEvent(QPaintEvent*) override {
                    QPainter painter(this);
                    glyph.paint(&painter,rect());
                }
            };
            auto icon = new DeviceIcon;
            icon->glyph = systemIcon(*this,mobile?"phone":"computer",QStyle::SP_ComputerIcon);
            int side = fontMetrics().height()*3/2;
            icon->setFixedSize(side,side);
            row->addSpacing(spacing(*this));
            row->addWidget(icon);
            row->addSpacing(spacing(*this));
            row->setContentsMargins(10,12,10,12);
            if (local) detail = detail.isEmpty() ? "This device" : "This device · " + detail;
            if (pending) detail += " · " + item["short"].toString();
            auto lines = new QVBoxLayout;
            lines->setContentsMargins(4, 0, 4, 0);
            lines->setSpacing(2);
            for (auto line : {label(name, true, 115), label(detail)}) {
                line->setToolTip(line->text());
                line->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
                lines->addWidget(line);
            }
            row->addLayout(lines, 1);
            if (pending) {
                button(row, "Deny", [=]{ send({{"op","deny"}, {"id",id}}); });
                button(row, "Approve", [=]{
                    if (confirm("Approve device", "Allow " + name + " to join your account and access shared data?\n\n" + detail))
                        send({{"op","accept"}, {"id",id}});
                });
            } else {
                auto menuButton = new IconButton("Device actions", "view-more", QStyle::SP_TitleBarMenuButton);
                menuButton->setAccessibleName("Actions for " + name);
                auto menu = new QMenu(menuButton);
                compact(*menu);
                menuButton->setMenu(menu);
                menuButton->setPopupMode(QToolButton::InstantPopup);
                row->addWidget(menuButton);
                auto add = actionsFor(*menu);
                add(menu, "Rename", {}, [=]{
                    auto next = QInputDialog::getText(this, "Rename device", "Device name",
                                                      QLineEdit::Normal, name).trimmed();
                    if (!next.isEmpty() && next != name)
                        send({{"op","rename"}, {"id",id}, {"name",next}});
                });
                if (!local) add(menu, "Notify", {}, [this,id]{ notifyDevice(id); });
                if (!local) add(menu, "Revoke access", {}, [=]{
                    if (confirm("Revoke device", "Stop syncing with " + name + "? Existing copies may remain."))
                        send({{"op","revoke"}, {"id",id}});
                });
            }
            group->addWidget(panel);
        }
    }

    void display(QJsonObject state, QString error = {})
    {
        const auto previous = owner;
        owner = state["owner"].toString();
        const auto account = state["account"].toString();
        currentAccount = account;
        header->setVisible(!account.isEmpty() || state["offline"].toBool());
        auto page = new Panel(Surface::Content);
        const int pad = spacing(*this);
        auto center = new QWidget;
        center->setMaximumWidth(columnWidth());
        auto body = new QVBoxLayout(center);
        body->setContentsMargins(pad*3, pad*3, pad*3, pad*3);
        body->setSpacing(pad*2);
        body->addStretch();
        auto columns = new QHBoxLayout;
        columns->addStretch();
        columns->addWidget(center, 100);
        columns->addStretch();
        page->box()->addLayout(columns);
        if (!account.isEmpty()) {
            auto requests = state["requests"].toArray();
            if (!requests.isEmpty()) {
                body->addWidget(label("Link requests",true,135));
                list(body, requests, true);
                body->addSpacing(pad*4);
            }
            auto row = new QHBoxLayout;
            row->addWidget(label("Devices",true,150));
            row->addStretch();
            if (state["devices"].toArray().size()>1) {
                auto notify = new IconButton("Notify all devices","notifications",QStyle::SP_MessageBoxInformation);
                connect(notify,&QToolButton::clicked,this,[this]{ notifyDevice("all"); });
                row->addWidget(notify);
            }
            if (state["pairing"].toBool(true))
                button(row, "Invite device", [this]{ send({{"op","invite"}}); });
            else
                row->addWidget(label("Pairing unavailable"));
            body->addLayout(row);
            list(body, state["devices"].toArray(), false);
        } else {
            auto setup = new QWidget;
            setup->setMinimumWidth(fontMetrics().averageCharWidth()*50);
            auto actions = new QVBoxLayout(setup);
            actions->setSpacing(pad*2);
            auto logo = new QLabel;
            logo->setPixmap(windowIcon().pixmap(fontMetrics().height()*5));
            actions->addWidget(logo, 0, Qt::AlignHCenter);
            const bool offline = state["offline"].toBool();
            auto heading = label("Centeral", true, 185);
            heading->setAlignment(Qt::AlignCenter);
            actions->addWidget(heading);
            if (!error.isEmpty()) {
                auto hint = label(error);
                hint->setWordWrap(true);
                hint->setAlignment(Qt::AlignCenter);
                actions->addWidget(hint);
            }
            actions->addSpacing(pad*4);
            auto primary = new QPushButton;
            primary->setDefault(true);
            auto emphasis = primary->font();
            emphasis.setBold(true);
            primary->setFont(emphasis);
            primary->setMinimumHeight(fontMetrics().height()+pad*5);
            auto choices = new QHBoxLayout;
            actions->addLayout(choices);
            primary->setProperty("smallthingzPrimary",true);
            choices->addWidget(primary);
            if (!error.isEmpty()) {
                primary->setText("Try again");
                connect(primary, &QPushButton::clicked, this, &Account::status);
            } else if (offline) {
                primary->setText("Resume sync");
                connect(primary, &QPushButton::clicked, this, [this]{ setSync(true); });
            } else {
                primary->setText("Create account");
                connect(primary, &QPushButton::clicked, this, [this]{ send({{"op","create"}}); });
                auto joinButton = new QPushButton("Join account");

                joinButton->setMinimumHeight(fontMetrics().height()+pad*5);
                connect(joinButton, &QPushButton::clicked, this, &Account::join);
                choices->addWidget(joinButton);
            }
            body->addWidget(setup, 0, Qt::AlignHCenter);
        }
        body->addStretch();
        auto scroll = content.verticalScrollBar();
        int position = !owner.isEmpty() && previous == owner ? scroll->value() : 0;
        scrollContent(content, page);
        scroll->setValue(position);
        ready();
    }

    void setSync(bool on)
    {
        busy();
        auto process = new QProcess(this);
        auto timer = new QTimer(process);
        timer->setSingleShot(true);
        connect(timer, &QTimer::timeout, process, &QProcess::kill);
        connect(process, &QProcess::errorOccurred, this, [=](QProcess::ProcessError error){
            if (error != QProcess::FailedToStart) return;
            process->deleteLater();
            failed("Cannot reach the user service manager.");
        });
        connect(process, &QProcess::finished, this, [=](int code, QProcess::ExitStatus result){
            timer->stop();
            process->deleteLater();
            if (code || result != QProcess::NormalExit) {
                failed(on ? "Could not start sync." : "Could not pause sync.");
                return;
            }
            prefs.setValue("paused", !on);
            prefs.sync();
            if (prefs.status() != QSettings::NoError) {
                failed("Could not save the sync setting.");
                return;
            }
            startupChecks = on ? 40 : 0;
            status();
        });
        timer->start(60000);
        QStringList args{"--user", on ? "enable" : "disable", "--now", "centeral-provider.service"};
        if (on) args << "centeral-wake.service";
        process->start("/usr/bin/systemctl", args);
    }

    void settings()
    {
        auto body = detailPage(80);
        auto page = options.widget();
        const int gap = spacing(*this);
        body->addWidget(label("Settings",true,150));
        auto field = [&](QString text){
            auto panel = new Panel(Surface::Side,nullptr,QBoxLayout::LeftToRight);
            auto row = panel->box();
            row->setContentsMargins(3*gap,2*gap,2*gap,2*gap);
            row->addWidget(label(text,true),1);
            body->addWidget(panel);
            return row;
        };
        auto modes = new QButtonGroup(page);
        auto row = field("Appearance");
        for (auto name : {"System","Light","Dark"}) {
            auto option = new QPushButton(name);
            option->setCheckable(true);
            int index = modes->buttons().size();
            modes->addButton(option,index);
            option->setChecked(index==static_cast<int>(desktop.themeMode()));
            row->addWidget(option);
        }
        connect(modes,&QButtonGroup::idClicked,page,[this](int index){
            prefs.setValue("appearance", index);
            desktop.setThemeMode(static_cast<ThemeMode>(index));
        });
        auto sync = field("Sync");
        button(sync,currentAccount.isEmpty()?"Resume sync":"Pause sync",[this]{
            closeSettings();
            setSync(currentAccount.isEmpty());
        });
        if (!currentAccount.isEmpty()) {
            auto account = field("Account ID");
            auto id = label(currentAccount.left(8)+"…"+currentAccount.right(8));
            id->setToolTip(currentAccount);
            id->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
            account->addWidget(id);
            auto copy = new IconButton("Copy account ID","edit-copy",QStyle::SP_FileIcon);
            connect(copy,&QToolButton::clicked,page,[this]{ QApplication::clipboard()->setText(currentAccount); });
            account->addWidget(copy);
        }
    }

    void closeSettings()
    {
        options.hide();
        if (auto page = options.takeWidget()) page->deleteLater();
        back.hide();
        header->setVisible(!currentAccount.isEmpty() || prefs.value("paused",false).toBool());
        preferences.show();
        refresh.show();
        content.show();
        preferences.setFocus();
    }

    void failed(QString message)
    {
        startupChecks = 0;
        display({}, message);
    }

    void status() { send({{"op","status"}}); }

    void send(QJsonObject request)
    {
        const auto op = request["op"].toString();
        if (!owner.isEmpty() && op != "status") request.insert("owner", owner);
        busy(op == "join" ? "Approve this device on the other device." : QString());
        auto helper = new QProcess(this);
        auto timeout = new QTimer(helper);
        timeout->setSingleShot(true);
        connect(timeout, &QTimer::timeout, helper, &QProcess::kill);
        connect(helper, &QProcess::errorOccurred, this, [=](QProcess::ProcessError error){
            if (error != QProcess::FailedToStart) return;
            helper->deleteLater();
            failed("Cannot start centeral-account. Check the installation.");
        });
        const auto expiry = QDateTime::currentMSecsSinceEpoch() + 300000;
        connect(helper, &QProcess::finished, this, [=](int exitCode, QProcess::ExitStatus result){
            helper->deleteLater();
            if (!timeout->isActive()) {
                failed("Request timed out. Refresh to check the account.");
                return;
            }
            timeout->stop();
            auto doc = QJsonDocument::fromJson(helper->readAllStandardOutput());
            auto reply = doc.object();
            auto error = reply["error"].toString();
            if (!error.isEmpty() || exitCode || result != QProcess::NormalExit || !doc.isObject()
                || (op == "status" && !reply["account"].isString())
                || (op == "invite" && reply["code"].toString().isEmpty())) {
                failed(error.isEmpty() ? "Account request failed." : error);
                return;
            }
            if (op == "status") {
                if (reply["offline"].toBool()) {
                    prefs.sync();
                    if (prefs.status() != QSettings::NoError) {
                        failed("Could not read the sync setting.");
                        return;
                    }
                    if (!prefs.value("paused", false).toBool()) {
                        if (!startupChecks) setSync(true);
                        else if (--startupChecks) QTimer::singleShot(1200, this, &Account::status);
                        else failed("Could not start sync.");
                        return;
                    }
                }
                startupChecks = 0;
                display(reply);
                return;
            }
            if (op == "invite") {
                ready();
                invite(reply["code"].toString(), reply["expires_ms"].toInteger(expiry));
                return;
            }
            status();
        });
        timeout->start(op == "join" ? 640000 : op == "status" ? 10000 : 30000);
        helper->start(QCoreApplication::applicationDirPath() + "/centeral-account");
        helper->write(QJsonDocument(request).toJson(QJsonDocument::Compact) + '\n');
        helper->closeWriteChannel();
    }

public:
    explicit Account(DesktopUi &ui) : desktop(ui)
    {
        const int mode = prefs.value("appearance", 0).toInt();
        if (mode >= 0 && mode <= 2) desktop.setThemeMode(static_cast<ThemeMode>(mode));
        setWindowTitle("Centeral");
        setWindowIcon(QIcon(":/centeral/centeral.svg"));
        setMinimumSize(520, 480);
        resize(540, 480);
        auto layout = new QVBoxLayout(this);
        layout->setContentsMargins(0, 0, 0, 0);
        layout->setSpacing(0);
        header = new Panel(Surface::Side, nullptr, QBoxLayout::LeftToRight);
        auto strip = header->box();
        strip->setContentsMargins(0,0,0,0);
        strip->setSpacing(0);
        auto toolbar = new QWidget;
        toolbar->setMaximumWidth(columnWidth());
        strip->addStretch();
        strip->addWidget(toolbar,1);
        strip->addStretch();
        auto bar = new QHBoxLayout(toolbar);
        bar->setContentsMargins(14, 8, 14, 8);
        bar->setSpacing(8);
        auto logo = windowIcon().pixmap(24);
        if (!logo.isNull()) {
            auto icon = new QLabel;
            icon->setPixmap(logo);
            bar->addWidget(icon);
        }
        bar->addWidget(label("Centeral", true, 125), 1);
        header->hide();
        refresh.setToolTip("Refresh account (F5)");
        bar->addWidget(&refresh);
        back.hide();
        back.setShortcut(QKeySequence(Qt::Key_Escape));
        connect(&back,&QToolButton::clicked,this,&Account::closeSettings);
        bar->insertWidget(0,&back);
        preferences.setShortcut(QKeySequence::Preferences);
        connect(&preferences, &QToolButton::clicked, this, &Account::settings);
        bar->addWidget(&preferences);
        refresh.setShortcut(QKeySequence::Refresh);
        connect(&refresh, &QToolButton::clicked, this, &Account::status);
        layout->addWidget(header);
        content.setFrameShape(QFrame::NoFrame);
        useSlimBars(content, "accountScroll");
        layout->addWidget(&content, 1);
        useSlimBars(options,"settingsScroll");
        options.hide();
        layout->addWidget(&options,1);
        auto progressBar = new QProgressBar;
        progressBar->setRange(0, 0);
        progressBar->setTextVisible(false);
        progressBar->setAccessibleName("Account operation in progress");
        progressBar->setFixedSize(fontMetrics().averageCharWidth()*20,spacing(*this));
        auto tint = [progressBar]{
            auto palette = qApp->palette();
            palette.setColor(QPalette::Highlight,palette.color(QPalette::Text));
            progressBar->setPalette(palette);
        };
        connect(qApp,&QGuiApplication::paletteChanged,progressBar,tint);
        tint();
        prompt.setTextFormat(Qt::PlainText);
        prompt.setAlignment(Qt::AlignCenter);
        progress.box()->addStretch();
        progress.box()->addWidget(progressBar, 0, Qt::AlignHCenter);
        progress.box()->addWidget(&prompt);
        progress.box()->addStretch();
        layout->addWidget(&progress, 1);
        status();
    }
};

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    app.setDesktopFileName("centeral");
    app.setApplicationName("Centeral");
    DesktopUi ui(app);
    Account window(ui);
    window.show();
    return app.exec();
}
