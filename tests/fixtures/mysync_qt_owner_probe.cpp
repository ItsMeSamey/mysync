// Owned test-only caller of the real installed-style Qt DSO. No test macro or
// helper process in account.cpp. Not linked or shipped into product.
#include <QApplication>
#include <QJsonDocument>
#include <QJsonObject>
#include <QTimer>
#include <QTreeWidget>
#include <QToolButton>
#include <QWidget>
#include <atomic>
#include <cassert>
#include <cstring>
#include <dlfcn.h>
#include <poll.h>
#include <unistd.h>
using Reply = int (*)(void*, const unsigned char*, std::size_t);
using Request = int (*)(const unsigned char*, std::size_t, int, void*, Reply);
using Entry = int (*)(int, char**, Request);
static std::atomic<int> requests{0};
static std::atomic<bool> retired{false};
static std::atomic<bool> rosterSeen{false};
static QWidget *accountWindow() {
    for (auto *w : QApplication::topLevelWidgets())
        if (w->windowTitle() == QStringLiteral("MySync")) return w;
    return nullptr;
}
static void scheduleRefresh() {
    auto *timer = new QTimer(qApp);
    timer->setInterval(10);
    QObject::connect(timer,&QTimer::timeout,qApp,[timer] {
        auto *w = accountWindow();
        auto *rows = w ? w->findChild<QTreeWidget*>("centeral-roster") : nullptr;
        if (!rows || rows->topLevelItemCount() != 1 || !rows->isVisible()) return;
        assert(rows->topLevelItem(0)->text(0) == QStringLiteral("Owned fixture"));
        for (auto *button : w->findChildren<QToolButton*>()) {
            if (button->accessibleName() == QStringLiteral("Refresh") && button->isEnabled()) {
                rosterSeen = true;
                timer->stop(); timer->deleteLater();
                button->click(); // one real native GUI refresh action
                return;
            }
        }
    });
    timer->start();
    QTimer::singleShot(6000,qApp,[]{ if (!retired) std::abort(); });
}
static int request(const unsigned char *input, std::size_t len, int cancel, void *ctx, Reply reply) {
    auto doc = QJsonDocument::fromJson(QByteArray(reinterpret_cast<const char *>(input), qsizetype(len)));
    assert(doc.isObject() && doc.object().value("op").toString() == QStringLiteral("status"));
    const int call = ++requests;
    assert(call <= 2);
    static constexpr char response[] = R"({"account":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","owner":"owned-lease","offline":false,"pairing":true,"devices":[{"id":"local","name":"Owned fixture","platform":"linux","local":true}],"requests":[]})";
    if (call == 1) {
        QMetaObject::invokeMethod(qApp, scheduleRefresh, Qt::QueuedConnection);
        return reply(ctx, reinterpret_cast<const unsigned char*>(response), sizeof(response)-1);
    }
    assert(rosterSeen);
    QMetaObject::invokeMethod(qApp, []{ auto *w = accountWindow(); assert(w); w->close(); }, Qt::QueuedConnection);
    pollfd fd{cancel,POLLIN|POLLHUP,0};
    assert(::poll(&fd,1,5000) == 1);
    unsigned char marker = 0;
    assert(::read(cancel,&marker,1) == 0); // exact owner closed the original write end
    retired = true;
    return reply(ctx,reinterpret_cast<const unsigned char*>(response),sizeof(response)-1);
}
int main(int argc,char **argv) {
    static_assert(sizeof(Request)==sizeof(void*));
    assert(argc == 2);
    auto *lib = dlopen(argv[1],RTLD_NOW|RTLD_LOCAL); assert(lib);
    auto entry = reinterpret_cast<Entry>(dlsym(lib,"mysync_ui_main_v2")); assert(entry);
    char *args[]{argv[0], nullptr};
    const int rc=entry(1,args,request);
    assert(rc==0 && requests==2 && rosterSeen && retired);
    return 0;
}
