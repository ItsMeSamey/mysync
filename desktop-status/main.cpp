// SPDX-License-Identifier: Apache-2.0
#include "window.hpp"
#include <cstdio>

int main(int argc, char **argv) {
    QApplication app(argc,argv);
    app.setApplicationName("Central Device Status");
    const bool check = app.arguments().mid(1) == QStringList{"--check-status"};
    if (!check && argc != 1) return 64;
    central::Window window;
    if (check) {
        // Check the same bound panel as interactive startup. Never print rows.
        QTimer poll;
        QObject::connect(&poll,&QTimer::timeout,&app,[&]{
            using central::Result;
            switch (window.status()) {
            case Result::Checking: return;
            case Result::Missing: std::puts("adapter-unavailable"); app.exit(3); break;
            case Result::Offline: std::puts("provider-offline"); app.exit(2); break;
            case Result::Failed: std::puts("check-failed"); app.exit(4); break;
            case Result::Ready: std::puts("provider-verified-read-only"); app.exit(0); break;
            }
        });
        poll.start(25);
        return app.exec();
    }
    window.show();
    return app.exec();
}
