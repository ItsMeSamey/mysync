// SPDX-License-Identifier: GPL-3.0-only
#include <algorithm>
#include <smallthingz/desktop_ui.hpp>
#include <smallthingz/widgets.hpp>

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
    QObject::connect(b, &QPushButton::clicked, b, action);
    row->addWidget(b);
}

class Account : public QWidget {
    QScrollArea content;
    IconButton refresh{"Refresh", "view-refresh", QStyle::SP_BrowserReload};
    QLabel notice;
    Panel *header = nullptr;
    QString owner, currentAccount;
    void notifyDevice(const QString &target) {
        auto process = new QProcess(this);
        notice.setText("Sending…");
        notice.show();
        connect(process, &QProcess::finished, this, [this, process](int code, QProcess::ExitStatus status) {
            notice.setText(code == 0 && status == QProcess::NormalExit ? "Sent." : "Some devices are offline.");
            process->deleteLater();
        });
        process->start("/usr/bin/centeral-passwords", {"--notify", currentAccount, target});
    }

    int startupChecks = 0;

    void invite(QString code, qint64 expires)
    {
        QDialog dialog(this);
        dialog.setWindowTitle("Invite device");
        QVBoxLayout layout(&dialog);
        layout.setContentsMargins(10, 8, 10, 8);
        layout.setSpacing(6);
        layout.addWidget(label("Enter this code in Join account on the other device."));
        auto secret = label(std::move(code));
        auto fixed = QFontDatabase::systemFont(QFontDatabase::FixedFont);
        fixed.setBold(true);
        fixed.setPixelSize(fontMetrics().height() + 2);
        secret->setFont(fixed);
        secret->setAlignment(Qt::AlignCenter);
        secret->setMargin(8);
        auto box = new Panel(Surface::Side);
        box->box()->addWidget(secret);
        layout.addWidget(box);
        auto remaining = label("");
        layout.addWidget(remaining);
        layout.addWidget(label("Approve only your own device."));
        auto actions = new QHBoxLayout;
        actions->addStretch();
        button(actions, "Check requests", [&]{ dialog.accept(); });
        layout.addLayout(actions);
        QTimer clock;
        QDeadlineTimer limit(std::clamp<qint64>(0, expires - QDateTime::currentMSecsSinceEpoch(), 300000));
        auto tick = [&]{
            auto ms = qMin(limit.remainingTime(), expires - QDateTime::currentMSecsSinceEpoch());
            if (ms <= 0) {
                clock.stop();
                secret->setText("Code expired");
                remaining->setText("Create a new invite to try again.");
            } else {
                auto seconds = (ms + 999) / 1000;
                remaining->setText(QString("Code expires in %1:%2").arg(seconds / 60)
                                   .arg(seconds % 60, 2, 10, QChar('0')));
            }
        };
        connect(&clock, &QTimer::timeout, &dialog, tick);
        clock.start(1000);
        tick();
        dialog.exec();
    }

    void join()
    {
        QDialog dialog(this);
        dialog.setWindowTitle("Join account");
        QFormLayout form(&dialog);
        form.setContentsMargins(10, 8, 10, 8);
        form.setSpacing(6);
        form.addRow(label("Choose Invite device on a linked device."));
        QLineEdit name(QSysInfo::machineHostName()), code;
        code.setEchoMode(QLineEdit::Password);
        form.addRow("Device name", &name);
        form.addRow("Invite code", &code);
        code.setFocus();
        auto actions = new QDialogButtonBox(QDialogButtonBox::Cancel);
        auto submit = actions->addButton("Join", QDialogButtonBox::AcceptRole);
        form.addRow(actions);
        auto validate = [&]{ submit->setEnabled(!name.text().trimmed().isEmpty()
                                               && !code.text().trimmed().isEmpty()); };
        for (auto input : {&name, &code})
            connect(input, &QLineEdit::textChanged, &dialog, validate);
        validate();
        connect(actions, &QDialogButtonBox::accepted, &dialog, &QDialog::accept);
        connect(actions, &QDialogButtonBox::rejected, &dialog, &QDialog::reject);
        if (dialog.exec())
            send({{"op","join"}, {"name",name.text().trimmed()}, {"code",code.text().trimmed()}});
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
        auto heading = pending ? QString("Approval requests") : QString("Linked devices");
        body->addWidget(label(heading + " (" + QString::number(entries.size()) + ")", true, 112));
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
            if (local) detail += "  /  This device";
            if (pending) detail += "  /  " + item["short"].toString();
            auto lines = new QVBoxLayout;
            lines->setContentsMargins(4, 0, 4, 0);
            lines->setSpacing(2);
            for (auto line : {label(name, true), label(detail)}) {
                line->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
                lines->addWidget(line);
            }
            row->addLayout(lines, 1);
            if (pending) {
                button(row, "Deny", [=]{ send({{"op","deny"}, {"id",id}}); });
                button(row, "Approve", [=]{
                    if (confirm("Approve device", "Allow " + name + " to join your account and sync passwords?\n\n" + detail))
                        send({{"op","accept"}, {"id",id}});
                });
            } else {
                button(row, "Rename", [=]{
                    auto next = QInputDialog::getText(this, "Rename device", "Device name",
                                                      QLineEdit::Normal, name).trimmed();
                    if (!next.isEmpty() && next != name)
                        send({{"op","rename"}, {"id",id}, {"name",next}});
                });
                if (!local) button(row, "Notify", [this,id]{ notifyDevice(id); });
                if (!local) button(row, "Revoke", [=]{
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
        header->setVisible(!account.isEmpty());
        auto page = new Panel(Surface::Content);
        auto body = new QVBoxLayout;
        page->box()->addLayout(body);
        int pad = spacing(*this);
        body->setContentsMargins(pad, pad, pad, pad);
        body->setSpacing(pad);
        if (!account.isEmpty()) {
            auto row = new QHBoxLayout;
            row->addWidget(label("Account ID", true, 112), 1);
            if (state["devices"].toArray().size()>1) button(row, "Notify all", [this]{ notifyDevice("all"); });
            if (state["pairing"].toBool(true))
                button(row, "Invite device", [this]{ send({{"op","invite"}}); });
            else
                row->addWidget(label("Pairing unavailable"));
            body->addLayout(row);
            auto id = new QLineEdit(account);
            id->setAccessibleName("Account ID");
            id->setReadOnly(true);
            id->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
            id->setCursorPosition(0);
            body->addWidget(id);
            list(body, state["requests"].toArray(), true);
            list(body, state["devices"].toArray(), false);
        } else {
            body->addStretch();
            auto setup = new QWidget;
            setup->setFixedWidth(std::clamp(fontMetrics().averageCharWidth()*40, 260, 360));
            auto actions = new QVBoxLayout(setup);
            actions->setSpacing(8);
            auto logo = new QLabel;
            logo->setPixmap(windowIcon().pixmap(48));
            actions->addWidget(logo, 0, Qt::AlignHCenter);
            const bool offline = state["offline"].toBool();
            auto heading = label(offline ? "Account offline" : "Centeral", true, 165);
            heading->setAlignment(Qt::AlignCenter);
            actions->addWidget(heading);
            auto hint = label(!error.isEmpty() ? error : offline ? "Reconnect to sync passwords." : "Sync MyPass across your devices.");
            hint->setWordWrap(true);
            hint->setAlignment(Qt::AlignCenter);
            actions->addWidget(hint);
            actions->addSpacing(6);
            auto primary = new QPushButton;
            primary->setDefault(true);
            primary->setMinimumHeight(fontMetrics().height()+18);
            primary->setStyleSheet("QPushButton:enabled { background: palette(highlight); color: palette(highlighted-text); border: 0; font-weight: bold; } QPushButton:pressed { border: 2px solid palette(text); }");
            actions->addWidget(primary);
            if (!error.isEmpty()) {
                primary->setText("Refresh account");
                connect(primary, &QPushButton::clicked, this, &Account::status);
            } else if (offline) {
                primary->setText("Start provider");
                connect(primary, &QPushButton::clicked, this, &Account::startProvider);
            } else {
                primary->setText("Create account");
                connect(primary, &QPushButton::clicked, this, [this]{ send({{"op","create"}}); });
                auto joinButton = new QPushButton("Join account");
                joinButton->setFlat(true);
                joinButton->setMinimumHeight(fontMetrics().height()+12);
                connect(joinButton, &QPushButton::clicked, this, &Account::join);
                actions->addWidget(joinButton);
            }
            body->addWidget(setup, 0, Qt::AlignHCenter);
        }
        body->addStretch();
        auto scroll = content.verticalScrollBar();
        int position = !owner.isEmpty() && previous == owner ? scroll->value() : 0;
        scrollContent(content, page);
        scroll->setValue(position);
        content.setEnabled(true);
        refresh.setEnabled(true);
        notice.hide();
    }

    void busy(QString message)
    {
        content.setEnabled(false);
        refresh.setEnabled(false);
        notice.setText(message);
        notice.show();
    }

    void startProvider()
    {
        if (!QProcess::startDetached("/usr/bin/systemctl", {"--user", "enable", "--now", "centeral-provider.service"})) {
            notice.setText("Could not start the provider. Check the installation.");
            notice.show();
            return;
        }
        busy("Starting provider...");
        startupChecks = 5;
        QTimer::singleShot(350, this, &Account::status);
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
        if (!startupChecks)
            busy(op == "join" ? "Approve on the inviting device." :
                 op == "status" ? "Checking account..." : "Updating account...");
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
                if (startupChecks && reply["offline"].toBool()) {
                    if (--startupChecks) QTimer::singleShot(1200, this, &Account::status);
                    else failed("Provider not ready. Refresh to check again.");
                    return;
                }
                startupChecks = 0;
                display(reply);
                return;
            }
            if (op == "invite") {
                notice.hide();
                invite(reply["code"].toString(), reply["expires_ms"].toInteger(expiry));
            }
            status();
        });
        timeout->start(op == "join" ? 330000 : op == "status" ? 10000 : 30000);
        helper->start(QCoreApplication::applicationDirPath() + "/centeral-account");
        helper->write(QJsonDocument(request).toJson(QJsonDocument::Compact) + '\n');
        helper->closeWriteChannel();
    }

public:
    Account()
    {
        setWindowTitle("Centeral");
        setWindowIcon(QIcon(":/centeral/centeral.svg"));
        setMinimumSize(520, 480);
        resize(540, 480);
        auto layout = new QVBoxLayout(this);
        layout->setContentsMargins(0, 0, 0, 0);
        layout->setSpacing(0);
        header = new Panel(Surface::Chrome, nullptr, QBoxLayout::LeftToRight);
        auto bar = header->box();
        bar->setContentsMargins(8, 5, 8, 5);
        auto logo = windowIcon().pixmap(24);
        if (!logo.isNull()) {
            auto icon = new QLabel;
            icon->setPixmap(logo);
            bar->addWidget(icon);
        }
        bar->addWidget(label("Centeral", true, 125), 1);
        refresh.setToolButtonStyle(Qt::ToolButtonTextBesideIcon);
        refresh.setToolTip("Refresh account (F5)");
        bar->addWidget(&refresh);
        refresh.setShortcut(QKeySequence::Refresh);
        connect(&refresh, &QToolButton::clicked, this, &Account::status);
        layout->addWidget(header);
        content.setFrameShape(QFrame::NoFrame);
        useSlimBars(content, "accountScroll");
        layout->addWidget(&content, 1);
        notice.setTextFormat(Qt::PlainText);
        notice.setWordWrap(true);
        notice.setContentsMargins(8, 5, 8, 0);
        layout->addWidget(&notice);
        status();
    }
};

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    DesktopUi ui(app);
    Account window;
    window.show();
    return app.exec();
}
