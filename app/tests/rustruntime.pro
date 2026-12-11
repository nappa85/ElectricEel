TEMPLATE = app
TARGET = rustruntime-test
QT = core gui testlib
CONFIG += console testcase c++11
DEFINES += APP_VERSION=\\\"test\\\"
INCLUDEPATH += ../thirdparty
INCLUDEPATH += ../../helper/session/abi
DEFINES += TESLA_BLE_LIBRARY=\\\"$$PWD/../lib/libteslable.so\\\"
LIBS += $$PWD/../thirdparty/libelectriceelcore.a -lpthread -ldl -lm
CONFIG += link_pkgconfig
PKGCONFIG += sailfishsecretscrypto
SOURCES += rustruntime_test.cpp ../src/keyvault.c ../src/teslaclient.cpp
HEADERS += ../src/teslaclient.h
