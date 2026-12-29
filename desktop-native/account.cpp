// SPDX-License-Identifier: GPL-3.0-only
#include <algorithm>
#include <smallthingz/desktop_ui.hpp>
#include <smallthingz/central/account.hpp>
#include <smallthingz/central/personal_apps.hpp>
#include <smallthingz/chrome.hpp>
#include <smallthingz/properties.hpp>
#include "instance.hpp"

using namespace smallthingz;
using namespace smallthingz::central;

static QLabel *label(QString text, bool bold=false, int =100) {
    return bold ? accountHeading(std::move(text)) : accountLabel(std::move(text));
}

template<class Action>
static void button(QBoxLayout *row, QString text, Action action) {
    auto *b=new QPushButton(text);
    b->setProperty("smallthingzPrimary",text=="Invite device"||text=="Approve"||text=="Check requests");
    QObject::connect(b,&QPushButton::clicked,b,action);row->addWidget(b);
}

class Account : public AccountFrame {
    DesktopUi &desktop;
    QSettings prefs{QSettings::IniFormat,QSettings::UserScope,"centeral","desktop"};
    IconButton preferences{"Settings","preferences-system",QStyle::SP_FileDialogDetailedView};
    IconButton back{"Back","go-previous",QStyle::SP_ArrowBack};
    IconButton refresh{"Refresh","view-refresh",QStyle::SP_BrowserReload};
    QScrollArea content,options;
    QWidget *spacer_=nullptr;
    QAction *backAction_=nullptr,*refreshAction_=nullptr,*preferencesAction_=nullptr;
    QAction *inviteAction_=nullptr,*notifyAllAction_=nullptr,*appsAction_=nullptr;
    QPointer<AccountRoster> roster_;
    QString owner,currentAccount,selection_;
    QString operationMessage_;

    void toolbarMode(bool detail) {
        backAction_->setVisible(detail);preferencesAction_->setVisible(!detail);
        refreshAction_->setVisible(!detail);appsAction_->setVisible(!detail&&!currentAccount.isEmpty());inviteAction_->setVisible(!detail&&!currentAccount.isEmpty());
        notifyAllAction_->setVisible(!detail&&!currentAccount.isEmpty()&&notifyAllAction_->property("available").toBool());
    }
    void busy(QString instruction={}) { operation(true,instruction); }
    void ready() {
        operation(false,operationMessage_);
        if(roster_)if(auto *actions=findChild<QPushButton*>("centeral-device-actions"))
            actions->setEnabled(!roster_->selectedDevice().id.isEmpty());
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

    QVBoxLayout *detailPage(int) {
        auto *page=new QWidget;
        auto *body=accountPage(page);
        scrollContent(options,page);
        toolbarMode(true);showPage(&options);back.setFocus();
        return body;
    }
    void invite(QString code, qint64 expires)
    {
        auto body = detailPage(64);
        body->addWidget(label("Invite device",true));
        body->addWidget(label("Choose Join account on the other device."));
        auto box = new QGroupBox;
        auto codeLayout = new QVBoxLayout(box);
        auto secret = label(std::move(code));
        auto fixed = QFontDatabase::systemFont(QFontDatabase::FixedFont);
        fixed.setBold(true);
        fixed.setPixelSize(fontMetrics().height());
        secret->setFont(fixed);
        secret->setAlignment(Qt::AlignLeft|Qt::AlignVCenter);
        secret->setTextInteractionFlags(Qt::TextSelectableByMouse|Qt::TextSelectableByKeyboard);
        secret->setWordWrap(true);
        codeLayout->addWidget(secret);
        body->addWidget(box);
        auto row = new QHBoxLayout;
        auto remaining = label("");
        row->addWidget(remaining,1);
        button(row,"Check requests",[this]{ closeSettings(); status(); });
        body->addLayout(row);
        body->addStretch(1);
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

    void join() {
        auto *body=detailPage(58);
        body->addWidget(accountHeading(tr("Join account")));
        auto *form=new PropertiesForm;
        auto *name=new QLineEdit(QSysInfo::machineHostName());
        form->addField(tr("&Device name"),name);
        auto *input=new QWidget;auto *row=new QHBoxLayout(input);
        row->setContentsMargins(0,0,0,0);row->setSpacing(spacing(*this));
        auto *code=new QLineEdit;code->setAccessibleName(tr("Invite code"));
        code->setEchoMode(QLineEdit::Password);
        code->setInputMethodHints(Qt::ImhSensitiveData|Qt::ImhNoPredictiveText);
        auto *reveal=new IconButton(tr("Show code"),"view-reveal",QStyle::SP_DialogOpenButton);
        reveal->setCheckable(true);row->addWidget(code,1);row->addWidget(reveal);
        form->addField(tr("&Invite code"),input);body->addWidget(form);
        auto *mask=new QTimer(code);mask->setSingleShot(true);
        connect(mask,&QTimer::timeout,reveal,[=]{reveal->setChecked(false);});
        connect(reveal,&QToolButton::toggled,code,[=](bool visible){
            if(visible)mask->start(10000);else mask->stop();
            code->setEchoMode(visible?QLineEdit::Normal:QLineEdit::Password);
            reveal->setToolTip(visible?tr("Hide code"):tr("Show code"));
            reveal->setAccessibleName(reveal->toolTip());
            reveal->setIcon(systemIcon(*reveal,visible?"view-conceal":"view-reveal",QStyle::SP_DialogOpenButton));
        });
        connect(qApp,&QGuiApplication::applicationStateChanged,code,[reveal](Qt::ApplicationState state){
            if(state!=Qt::ApplicationActive)reveal->setChecked(false);
        });
        auto *submit=new QPushButton(tr("Join account"));submit->setObjectName("centeral-join-submit");
        submit->setProperty("smallthingzPrimary",true);submit->setDefault(true);
        body->addWidget(submit,0,Qt::AlignRight);body->addStretch(1);
        auto validate=[=]{submit->setEnabled(!name->text().trimmed().isEmpty()&&!code->text().trimmed().isEmpty());};
        for(auto *field:{name,code}){
            connect(field,&QLineEdit::textChanged,submit,validate);
            connect(field,&QLineEdit::returnPressed,submit,&QPushButton::click);
        }
        connect(submit,&QPushButton::clicked,code,[=]{
            QJsonObject request{{"op","join"},{"name",name->text().trimmed()},{"code",code->text().trimmed()}};
            code->clear();closeSettings();send(request);
        });
        validate();code->setFocus();
    }
    bool confirm(QString title, QString text)
    {
        QMessageBox box(QMessageBox::Question, title, {}, QMessageBox::Yes | QMessageBox::No, this);
        box.setTextFormat(Qt::PlainText);
        box.setText(text);
        box.setDefaultButton(QMessageBox::No);
        return box.exec() == QMessageBox::Yes;
    }

    void actionsForDevice(QMenu &menu,const AccountDevice &device) {
        if(device.id.isEmpty())return;
        const auto id=device.id,name=device.name;
        auto add=smallthingz::actionsFor(menu);
        if(device.pending) {
            add(&menu,tr("Approve"),{},[=]{
                if(confirm(tr("Approve device"),tr("Allow %1 to join your account and access shared data?\n\n%2 · %3").arg(name,device.platform,device.shortId)))
                    send({{"op","accept"},{"id",id}});
            });
            add(&menu,tr("Deny"),{},[=]{send({{"op","deny"},{"id",id}});});
        } else {
            add(&menu,tr("Rename"),{},[=]{
                auto next=QInputDialog::getText(this,tr("Rename device"),tr("Device name"),QLineEdit::Normal,name).trimmed();
                if(!next.isEmpty()&&next!=name)send({{"op","rename"},{"id",id},{"name",next}});
            });
            if(!device.local) {
                add(&menu,tr("Notify"),{},[this,id]{notifyDevice(id);});
                add(&menu,tr("Revoke access"),{},[=]{
                    if(confirm(tr("Revoke device"),tr("Stop syncing with %1? Existing copies may remain.").arg(name)))
                        send({{"op","revoke"},{"id",id}});
                });
            }
        }
    }
    void deviceMenu(QWidget *anchor,const QPoint &global) {
        if(!roster_||operationPending())return;
        auto device=roster_->selectedDevice();
        if(device.id.isEmpty())return;
        ChromeMenu menu(anchor);actionsForDevice(menu,device);menu.exec(global);
    }
    void display(QJsonObject state,QString error={}) {
        const auto previous=currentAccount;
        if(roster_&&previous==state["account"].toString())selection_=roster_->selectedDevice().id;
        else selection_.clear();
        owner=state["owner"].toString();currentAccount=state["account"].toString();
        roster_=nullptr;operationMessage_.clear();
        const bool offline=state["offline"].toBool();
        auto *page=new QWidget;auto *body=accountPage(page);
        if(!currentAccount.isEmpty()) {
            const auto requests=state["requests"].toArray(),devices=state["devices"].toArray();
            const bool canPair=state["pairing"].toBool(true);
            inviteAction_->setEnabled(canPair);
            notifyAllAction_->setProperty("available",devices.size()>1);
            if(!canPair)operationMessage_=tr("Pairing unavailable");
            QList<AccountDevice> rows;
            for(const QJsonValue value:requests)rows.append(AccountDevice{value["id"].toString(),value["name"].toString().simplified(),value["platform"].toString().simplified(),value["short"].toString(),false,true});
            for(const QJsonValue value:devices)rows.append(AccountDevice{value["id"].toString(),value["name"].toString().simplified(),value["platform"].toString().simplified(),{},value["local"].toBool(),false});
            auto *heading=new QHBoxLayout;heading->addWidget(accountHeading(tr("Devices")),1);
            auto *actions=new QPushButton(tr("Actions…"));actions->setObjectName("centeral-device-actions");
            heading->addWidget(actions);body->addLayout(heading);
            roster_=new AccountRoster(page);roster_->replace(rows,selection_);
            body->addWidget(roster_,1);
            connect(actions,&QPushButton::clicked,roster_,[this,actions]{deviceMenu(actions,actions->mapToGlobal(QPoint(0,actions->height())));});
            roster_->setContextMenuPolicy(Qt::CustomContextMenu);
            connect(roster_,&QTreeWidget::customContextMenuRequested,roster_,[this](QPoint point){
                auto *item=roster_->itemAt(point);if(!item)return;
                roster_->setCurrentItem(item);deviceMenu(roster_,roster_->viewport()->mapToGlobal(point));
            });
            connect(roster_,&QTreeWidget::itemSelectionChanged,actions,[this,actions]{actions->setEnabled(!operationPending()&&roster_&&!roster_->selectedDevice().id.isEmpty());});
            actions->setEnabled(!rows.isEmpty());
        } else {
            auto *title=accountHeading(offline?tr("Sync paused"):error.isEmpty()?tr("Set up Centeral"):tr("Account unavailable"));
            body->addWidget(title);
            if(!error.isEmpty()) {
                auto *hint=accountLabel(error);hint->setWordWrap(true);body->addWidget(hint);
            }
            auto *choices=new QHBoxLayout;
            if(!error.isEmpty())button(choices,tr("Try again"),[this]{status();});
            else if(offline)button(choices,tr("Resume sync"),[this]{setSync(true);});
            else {
                button(choices,tr("Create account"),[this]{send({{"op","create"}});});
                button(choices,tr("Join account"),[this]{join();});
            }
            choices->addStretch(1);body->addLayout(choices);body->addStretch(1);
            notifyAllAction_->setProperty("available",false);inviteAction_->setEnabled(false);
        }
        scrollContent(content,page);toolbarMode(false);showPage(&content);ready();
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

    void apps(QJsonArray inventory) {
        auto *body=detailPage(80);body->addWidget(accountHeading(tr("Apps")));
        auto *tree=new PersonalAppsRoster;QList<AppDataSummary> rows;
        for(const QJsonValue value:inventory) {
            const auto app=value.toObject();AppDataSummary row{app.value("id").toString(),app.value("display_name").toString(),{}};
            for(const QJsonValue v:app.value("resources").toArray()) {
                auto entry=v.toObject();row.items.append(AppDataItem{entry.value("display_name").toString(),entry.value("kind").toString()});
            }
            rows.append(std::move(row));
        }
        tree->replace(rows);
        if(inventory.isEmpty())body->addWidget(accountLabel(tr("No app data")));
        body->addWidget(tree,1);tree->setFocus();
    }
    void settings() {
        auto *body=detailPage(80);auto *page=options.widget();
        body->addWidget(accountHeading(tr("Settings")));
        auto *form=new PropertiesForm(page);
        auto *modes=new QComboBox; modes->setObjectName("centeral-appearance");
        modes->addItems({tr("System"),tr("Light"),tr("Dark")});
        modes->setCurrentIndex(static_cast<int>(desktop.themeMode()));
        form->addField(tr("&Appearance"),modes);
        connect(modes,&QComboBox::activated,page,[this](int index){
            if(static_cast<int>(desktop.themeMode())==index)return;
            prefs.setValue("appearance",index);desktop.setThemeMode(static_cast<ThemeMode>(index));
        });
        if(!currentAccount.isEmpty()) {
            auto *field=new QWidget;auto *row=new QHBoxLayout(field);row->setContentsMargins(0,0,0,0);
            auto *id=new QLineEdit(currentAccount);id->setReadOnly(true);id->setAccessibleName(tr("Account ID"));
            id->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));row->addWidget(id,1);
            auto *copy=new IconButton(tr("Copy account ID"),"edit-copy",QStyle::SP_FileIcon);
            connect(copy,&QToolButton::clicked,page,[this]{QApplication::clipboard()->setText(currentAccount);});
            row->addWidget(copy);form->addField(tr("Account ID"),field);
        }
        if(!currentAccount.isEmpty()||prefs.value("paused",false).toBool()) {
            auto *sync=new QPushButton(currentAccount.isEmpty()?tr("Resume sync"):tr("Pause sync"));
            connect(sync,&QPushButton::clicked,page,[this]{closeSettings();setSync(currentAccount.isEmpty());});
            form->addField(tr("Sync"),sync);
        }
        body->addWidget(form);body->addStretch(1);
    }
    void closeSettings() {
        showPage(&content);if(auto *page=options.takeWidget())page->deleteLater();
        toolbarMode(false);preferences.setFocus();
    }
    void failed(QString message)
    {
        startupChecks = 0;
        display({}, message);
    }

    void status() { send({{"op","status"}}); }
    void requestFailed(const QString &op,QString error) {
        if(op=="apps") { ready();message(error);return; }
        failed(std::move(error));
    }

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
            requestFailed(op,"Cannot start centeral-account. Check the installation.");
        });
        const auto expiry = QDateTime::currentMSecsSinceEpoch() + 300000;
        connect(helper, &QProcess::finished, this, [=](int exitCode, QProcess::ExitStatus result){
            helper->deleteLater();
            if (!timeout->isActive()) {
                requestFailed(op,"Request timed out. Refresh to check the account.");
                return;
            }
            timeout->stop();
            auto doc = QJsonDocument::fromJson(helper->readAllStandardOutput());
            auto reply = doc.object();
            auto error = reply["error"].toString();
            if (!error.isEmpty() || exitCode || result != QProcess::NormalExit || !doc.isObject()
                || (op == "status" && !reply["account"].isString())
                || (op == "invite" && reply["code"].toString().isEmpty())) {
                requestFailed(op,error.isEmpty() ? "Account request failed." : error);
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
            if(op=="apps") {
                if(!reply["personal_apps"].isArray()) {requestFailed(op,tr("App data inventory unavailable"));return;}
                ready();apps(reply["personal_apps"].toArray());return;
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
    explicit Account(DesktopUi &ui):desktop(ui) {
        const int mode=prefs.value("appearance",0).toInt();
        if(mode>=0&&mode<=2)desktop.setThemeMode(static_cast<ThemeMode>(mode));
        setWindowTitle(tr("Centeral"));setWindowIcon(qApp->windowIcon());
        setMinimumSize(420,300);resize(860,520);
        auto &toolbar=accountToolbar();
        addBrand(windowIcon());
        back.setShortcut(QKeySequence(Qt::Key_Escape));connect(&back,&QToolButton::clicked,this,&Account::closeSettings);
        backAction_=toolbar.addWidget(&back);
        refresh.setToolTip(tr("Refresh account (F5)"));refresh.setShortcut(QKeySequence::Refresh);
        connect(&refresh,&QToolButton::clicked,this,&Account::status);refreshAction_=toolbar.addWidget(&refresh);
        inviteAction_=addAccountAction(tr("Invite device"),"list-add",QStyle::SP_FileDialogNewFolder,[this]{send({{"op","invite"}});});
        notifyAllAction_=addAccountAction(tr("Notify all"),"notifications",QStyle::SP_MessageBoxInformation,[this]{notifyDevice("all");});
        appsAction_=addAccountAction(tr("Apps"),"view-grid",QStyle::SP_FileDialogDetailedView,[this]{send({{"op","apps"}});});
        spacer_=new QWidget;spacer_->setSizePolicy(QSizePolicy::Expanding,QSizePolicy::Preferred);toolbar.addWidget(spacer_);
        preferences.setShortcut(QKeySequence::Preferences);connect(&preferences,&QToolButton::clicked,this,&Account::settings);
        preferencesAction_=toolbar.addWidget(&preferences);toolbarMode(false);
        content.setFrameShape(QFrame::NoFrame);options.setFrameShape(QFrame::NoFrame);
        useSlimBars(content,"accountScroll");useSlimBars(options,"settingsScroll");
        addPage(&content);addPage(&options);showPage(&content);
        status();
    }
};

int main(int argc,char **argv) {
    QApplication app(argc,argv);
    app.setDesktopFileName("centeral");app.setApplicationName("Centeral");
    app.setApplicationDisplayName("Centeral");app.setOrganizationName("SmallThingz");
    app.setWindowIcon(QIcon(":/centeral/centeral.svg"));
    QPointer<Account> window;
    centeral::desktop::Instance instance;
    switch(instance.start([&window](const QByteArray &token){if(window)centeral::desktop::activateAccountWindow(*window,token);})) {
        case centeral::desktop::Instance::Result::Activated:return 0;
        case centeral::desktop::Instance::Result::Failed:
            qWarning("Could not activate Centeral's existing window.");return 1;
        case centeral::desktop::Instance::Result::Primary:break;
    }
    DesktopUi ui(app);
    Account account(ui);window=&account;account.show();
    return app.exec();
}
