// SPDX-License-Identifier: GPL-3.0-only
#pragma once
#include <QLocalServer>
#include <QLocalSocket>
#include <QLockFile>
#include <QStandardPaths>
#include <QCryptographicHash>
#include <QDeadlineTimer>
#include <QThread>
#include <QTimer>
#include <QWindow>
#include <QWidget>
#include <QApplication>
#include <QPointer>
#include <QDir>
#include <QFileInfo>
#include <memory>
#include <functional>

namespace centeral::desktop {
// Single authority per graphical login. Only the lock owner may unlink a
// stale socket. A failed launch never constructs a second account window.
// Local IPC transports just a compositor-issued activation token, not account
// state, commands, preferences or credentials.
class Instance final : public QObject {
    enum { MaxTokenBytes=4096 };
    QLocalServer server_;
    std::unique_ptr<QLockFile> lock_;
    QString address_;
    std::function<void(const QByteArray &)> activate_;
    static bool valid(const QByteArray &token) {
        return token.size()<=MaxTokenBytes && !token.contains('\0') && !token.contains('\n') && !token.contains('\r');
    }
    void accept() {
        while(auto *socket=server_.nextPendingConnection()) {
            socket->setReadBufferSize(MaxTokenBytes+2);
            auto *timeout=new QTimer(socket); timeout->setSingleShot(true);
            connect(timeout,&QTimer::timeout,socket,&QLocalSocket::abort);
            connect(socket,&QLocalSocket::disconnected,socket,&QObject::deleteLater);
            auto read=[this,socket,timeout] {
                if(socket->bytesAvailable()>MaxTokenBytes+1) {socket->abort();return;}
                if(!socket->canReadLine())return;
                const auto token=socket->readLine().chopped(1);
                if(!valid(token)||socket->bytesAvailable()!=0) {socket->abort();return;}
                timeout->stop();socket->disconnect(this);
                if(activate_)activate_(token);
                socket->write("OK\n");socket->flush();socket->disconnectFromServer();
            };
            connect(socket,&QLocalSocket::readyRead,this,read);
            timeout->start(3000);read();
        }
    }
public:
    enum class Result { Primary, Activated, Failed };
    ~Instance() override { server_.close(); }
    Result start(std::function<void(const QByteArray &)> activate) {
        const auto runtime=QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation);
        if(runtime.isEmpty()||!QFileInfo(runtime).isDir())return Result::Failed;
        QByteArray display;
        const auto platform=QGuiApplication::platformName();
        if(platform.startsWith(QStringLiteral("wayland"))||!qEnvironmentVariableIsEmpty("WAYLAND_DISPLAY")) {
            auto socket=qEnvironmentVariable("WAYLAND_DISPLAY",QStringLiteral("wayland-0"));
            if(QDir::isRelativePath(socket))socket=QDir(runtime).filePath(socket);
            const auto canonical=QFileInfo(socket).canonicalFilePath();if(!canonical.isEmpty())socket=canonical;
            display="wayland:"+QDir::cleanPath(socket).toUtf8();
        } else if(platform==QStringLiteral("xcb")) display="x11:"+qgetenv("DISPLAY");
        else display=platform.toUtf8()+qgetenv("XDG_SESSION_ID");
        const QString session=QString::fromLatin1(QCryptographicHash::hash(display,QCryptographicHash::Sha256).toHex().left(16));
        address_=QDir(runtime).filePath(QStringLiteral("centeral-gui-")+session);
        lock_=std::make_unique<QLockFile>(address_+QStringLiteral(".lock"));
        lock_->setStaleLockTime(0); // PID/host owner checks, never retire a live lock by age.
        QDeadlineTimer deadline(4500);
        do {
            if(lock_->tryLock(0)) {
                QLocalServer::removeServer(address_);
                server_.setSocketOptions(QLocalServer::UserAccessOption);
                if(!server_.listen(address_))return Result::Failed;
                activate_=std::move(activate);
                connect(&server_,&QLocalServer::newConnection,this,[this]{accept();});
                return Result::Primary;
            }
            // Primary may still be constructing its socket. Connect only to
            // this runtime path; retry startup briefly, never open a duplicate.
            if(lock_->error()!=QLockFile::LockFailedError)return Result::Failed;
            QLocalSocket peer;peer.connectToServer(address_);
            if(peer.waitForConnected(qMin<qint64>(150,deadline.remainingTime()))) {
                auto token=qgetenv("XDG_ACTIVATION_TOKEN"); if(!valid(token))token.clear();
                peer.write(token+'\n');
                while(peer.bytesToWrite()&&deadline.remainingTime()>0)
                    if(!peer.waitForBytesWritten(int(deadline.remainingTime())))break;
                while(!peer.canReadLine()&&deadline.remainingTime()>0)
                    if(!peer.waitForReadyRead(int(deadline.remainingTime())))break;
                return peer.readLine()=="OK\n" ? Result::Activated : Result::Failed;
            }
            QThread::msleep(25);
        } while(!deadline.hasExpired());
        return Result::Failed;
    }
};

inline void activateAccountWindow(QWidget &main,const QByteArray &token) {
    if(main.isMinimized())main.setWindowState(main.windowState() & ~Qt::WindowMinimized);
    main.show();
    QWidget *target=QApplication::activeModalWidget();
    if(!target)target=&main;
    if(!QGuiApplication::platformName().startsWith(QStringLiteral("wayland")))target->raise();
    if(!target->windowHandle())return;
    // Qt's Wayland shell implementation consumes XDG_ACTIVATION_TOKEN in
    // QWindow::requestActivate. The compositor alone decides focus; keep
    // the token scoped to this synchronous request, never invent a serial.
    if(!token.isEmpty() && QGuiApplication::platformName().startsWith(QStringLiteral("wayland"))) {
        qputenv("XDG_ACTIVATION_TOKEN",token);
        target->windowHandle()->requestActivate();
        qunsetenv("XDG_ACTIVATION_TOKEN");
    } else target->windowHandle()->requestActivate();
}
}
