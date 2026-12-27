// SPDX-License-Identifier: GPL-3.0-only
#include <smallthingz/desktop_ui.hpp>
#include <smallthingz/widgets.hpp>

using namespace smallthingz;

static QLabel *label(QString text, bool bold = false)
{
    auto view = new QLabel;
    view->setTextFormat(Qt::PlainText);
    view->setTextInteractionFlags(Qt::NoTextInteraction);
    view->setText(text);
    auto font = view->font();
    font.setBold(bold);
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
    QString owner;

    void invite(QString code)
    {
        QDialog dialog(this);
        dialog.setWindowTitle("Link a device");
        QVBoxLayout layout(&dialog);
        layout.addWidget(label("Enter this code on your other device within 5 minutes."));
        auto secret = label(code);
        secret->setFont(QFontDatabase::systemFont(QFontDatabase::FixedFont));
        secret->setAlignment(Qt::AlignCenter);
        secret->setMargin(16);
        layout.addWidget(secret);
        layout.addWidget(label("Only approve requests from your own devices."));
        button(&layout, "Check requests", [&]{ dialog.accept(); });
        dialog.exec();
    }

    void join()
    {
        QDialog dialog(this);
        dialog.setWindowTitle("Join account");
        QFormLayout form(&dialog);
        QLineEdit name(QSysInfo::machineHostName()), code;
        code.setEchoMode(QLineEdit::Password);
        form.addRow("Device name", &name);
        form.addRow("Invite code", &code);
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

    void list(QBoxLayout *body, QJsonArray entries, bool pending)
    {
        if (entries.isEmpty()) return;
        body->addSpacing(6);
        body->addWidget(label(pending ? "Approval requests" : "Linked devices", true));
        for (QJsonValue item : entries) {
            const auto name = item["name"].toString();
            const auto id = item["id"].toString();
            const bool local = item["local"].toBool();
            auto panel = new Panel(Surface::Side, nullptr, QBoxLayout::LeftToRight);
            auto row = panel->box();
            auto detail = local ? QString("This device") : item["platform"].toString();
            if (pending) detail += "  /  " + item["short"].toString();
            auto title = label(name + "\n" + detail);
            title->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
            row->addWidget(title, 1);
            if (pending) {
                button(row, "Deny", [=]{ send({{"op","deny"}, {"id",id}}); });
                button(row, "Approve", [=]{
                    if (QMessageBox::question(this, "Approve device",
                        "Allow " + name.toHtmlEscaped() + " to join your account and sync passwords?",
                        QMessageBox::Yes | QMessageBox::No, QMessageBox::No) == QMessageBox::Yes)
                        send({{"op","accept"}, {"id",id}});
                });
            } else {
                button(row, "Rename", [=]{
                    auto next = QInputDialog::getText(this, "Rename device", "Device name",
                                                      QLineEdit::Normal, name).trimmed();
                    if (!next.isEmpty() && next != name)
                        send({{"op","rename"}, {"id",id}, {"name",next}});
                });
                if (!local) button(row, "Revoke", [=]{
                    if (QMessageBox::question(this, "Revoke device",
                        "Stop syncing with " + name.toHtmlEscaped() + "? Existing copies may remain.",
                        QMessageBox::Yes | QMessageBox::No, QMessageBox::No) == QMessageBox::Yes)
                        send({{"op","revoke"}, {"id",id}});
                });
            }
            body->addWidget(panel);
        }
    }

    void display(QJsonObject state)
    {
        owner = state["owner"].toString();
        const auto account = state["account"].toString();
        auto page = new Panel(Surface::Content);
        auto body = new QVBoxLayout;
        page->box()->addLayout(body);
        body->setContentsMargins(16, 14, 16, 14);
        body->setSpacing(10);
        auto actions = new QHBoxLayout;
        if (!account.isEmpty()) {
            body->addWidget(label("Account ID", true));
            auto id = new QLineEdit(account);
            id->setReadOnly(true);
            id->setCursorPosition(0);
            body->addWidget(id);
            button(actions, "Invite device", [this]{ send({{"op","invite"}}); });
        } else if (state["offline"].toBool()) {
            body->addWidget(label("Provider offline", true));
            body->addWidget(label("Start the Centeral provider to manage devices."));
            button(actions, "Start provider", [this]{
                if (!QProcess::startDetached("/usr/bin/centeral-provider", {})) {
                    notice.setText("Could not start the Centeral provider.");
                    return;
                }
                notice.setText("Starting provider...");
                content.setEnabled(false);
                refresh.setEnabled(false);
                QTimer::singleShot(1200, this, [this]{ status(); });
            });
        } else {
            body->addWidget(label("Set up this device", true));
            body->addWidget(label("Already use Centeral? Get an invite from a linked device."));
            button(actions, "Create account", [this]{ send({{"op","create"}}); });
            button(actions, "Join account", [this]{ join(); });
        }
        actions->addStretch();
        body->addLayout(actions);
        list(body, state["requests"].toArray(), true);
        list(body, state["devices"].toArray(), false);
        body->addStretch();
        scrollContent(content, page);
    }

    void status() { send({{"op","status"}}); }

    void send(QJsonObject request)
    {
        const auto op = request["op"].toString();
        if (!owner.isEmpty() && op != "status") request.insert("owner", owner);
        refresh.setEnabled(false);
        content.setEnabled(false);
        notice.setText(op == "join" ? "Approve this device on the inviting device." : "Working...");
        auto helper = new QProcess(this);
        connect(helper, &QProcess::errorOccurred, this, [=](QProcess::ProcessError error){
            if (error != QProcess::FailedToStart) return;
            helper->deleteLater();
            refresh.setEnabled(true);
            notice.setText("Cannot start centeral-account. Check the installation.");
        });
        connect(helper, &QProcess::finished, this, [=](int exitCode, QProcess::ExitStatus result){
            helper->deleteLater();
            auto doc = QJsonDocument::fromJson(helper->readAllStandardOutput());
            auto reply = doc.object();
            auto error = reply["error"].toString();
            refresh.setEnabled(true);
            if (!error.isEmpty() || exitCode || result != QProcess::NormalExit || !doc.isObject()
                || (op == "status" && !reply["account"].isString())
                || (op == "invite" && reply["code"].toString().isEmpty())) {
                notice.setText(error.isEmpty() ? "Account request failed. Refresh to retry." : error);
                return;
            }
            notice.clear();
            if (op == "status") {
                display(reply);
                content.setEnabled(true);
                return;
            }
            if (op == "invite") invite(reply["code"].toString());
            status();
        });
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
        resize(640, 540);
        auto layout = new QVBoxLayout(this);
        layout->setContentsMargins(0, 0, 0, 0);
        layout->setSpacing(0);
        auto header = new Panel(Surface::Chrome, nullptr, QBoxLayout::LeftToRight);
        auto bar = header->box();
        bar->setContentsMargins(20, 14, 20, 14);
        auto icon = new QLabel;
        icon->setPixmap(windowIcon().pixmap(32));
        bar->addWidget(icon);
        bar->addSpacing(6);
        auto title = label("Centeral", true);
        auto font = title->font();
        font.setPixelSize(22);
        title->setFont(font);
        bar->addWidget(title, 1);
        bar->addWidget(&refresh);
        refresh.setShortcut(QKeySequence::Refresh);
        connect(&refresh, &QToolButton::clicked, this, &Account::status);
        layout->addWidget(header);
        layout->addWidget(&content, 1);
        notice.setTextFormat(Qt::PlainText);
        notice.setWordWrap(true);
        notice.setContentsMargins(20, 0, 20, 0);
        layout->addWidget(&notice);
        auto info = label("MyPass uses Centeral to sync passwords between your approved devices.");
        info->setWordWrap(true);
        info->setContentsMargins(20, 12, 20, 12);
        layout->addWidget(info);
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
