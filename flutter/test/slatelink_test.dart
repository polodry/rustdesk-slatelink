import 'dart:io';
import 'dart:convert';
import 'package:flutter_hbb/slatelink/profiles.dart';
import 'dart:async';
import 'package:flutter_hbb/slatelink/handoff.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/slatelink/devices.dart';
import 'package:flutter_hbb/slatelink/settings.dart';
import 'package:flutter_hbb/slatelink/store.dart';

void main() {
  test('migrate the old host without leaking keys and keep multiple devices',
      () {
    final pc = savedPCs(
            {'pc_name': 'gaming', 'rustdesk_id': '123', 'pc_token': 'hidden'})
        .single;
    expect(pc.containsKey('pc_token'), isFalse);
    final list = savedPCs({
      'profiles': jsonEncode([
        pc,
        {'rustdesk_id': '456'}
      ])
    });
    expect(list.length, 2);
    expect(list.last['rustdesk_id'], '456');
    expect(savedPCs({'profiles': '[]', 'pc_name': 'gaming'}), isEmpty);
  });
  test('automatic switching requires a matching single-use selection', () {
    final pc = {'rustdesk_id': '123', 'pc_name': 'gaming', 'engine': 'auto'};
    SlateStore.nextAuto = pc;
    expect(SlateStore.takeAuto('456'), isNull);
    expect(SlateStore.takeAuto('123'), isNull);
    SlateStore.nextAuto = pc;
    expect(SlateStore.takeAuto('123'), pc);
    expect(SlateStore.takeAuto('123'), isNull);
  });
  testWidgets('pair a nearby PC from the desktop tab', (tester) async {
    final requests = <Config>[];
    await tester.pumpWidget(MaterialApp(home: Scaffold(
        body: SingleChildScrollView(child: SlateDevices(kvm: (req) async {
      requests.add(req);
      return {
        'devices': [],
        'discovered': [
          {'name': 'desk', 'id': '1'}
        ]
      };
    })))));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Pair'));
    await tester.pumpAndSettle();
    expect(requests[1], {'cmd': 'pair', 'id': '1'});
    await tester.pumpWidget(const SizedBox());
  });
  testWidgets(
      'Auto uses the authenticated hostname and rejects a conflicting profile',
      (tester) async {
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    final prepared = <String>[];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
      prepared.add('${call.method} ${call.arguments["pc_name"]}');
      return 'unpaired';
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    for (final name in ['other', '']) {
      final handoff = SlateHandoff(
          tester.element(find.byType(Scaffold)), '123', 'laptop', () => true,
          read: () async =>
              {'rustdesk_id': '123', 'engine': 'auto', 'pc_name': name})
        ..start();
      await tester.pump(const Duration(seconds: 1));
      handoff.stop();
    }
    expect(prepared, ['prepare laptop']);
  });
  testWidgets('consent, lock, stable readiness and revocation', (tester) async {
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    final calls = <String>[];
    final session = Completer<bool>();
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
      calls.add(call.method);
      if (call.method == 'start') return session.future;
      if (call.method == 'stop') {
        session.complete(true);
        return null;
      }
      return calls.length == 1 ? 'locked' : 'ready';
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
    await tester.pumpWidget(const MaterialApp(home: Scaffold()));
    var allowed = false;
    final handoff = SlateHandoff(
        tester.element(find.byType(Scaffold)), '123', 'PC', () => allowed,
        read: () async =>
            {'rustdesk_id': '123', 'engine': 'auto', 'pc_name': 'pc'})
      ..start();
    await tester.pump(const Duration(seconds: 1));
    expect(calls, isEmpty);
    allowed = true;
    for (final seconds in [2, 4, 2]) {
      await tester.pump(Duration(seconds: seconds));
    }
    expect(calls, ['prepare', 'prepare', 'prepare', 'start']);
    allowed = false;
    handoff.stop();
    await tester.pump(const Duration(seconds: 10));
    expect(calls.last, 'stop');
    expect(calls.length, 5);
  });
  test('only Auto may resolve an unnamed PC from a matching RustDesk ID', () {
    final cfg = <String, dynamic>{
      'rustdesk_id': '123 456',
      'engine': 'auto',
      'use_usb': false
    };
    expect(usePerformance(cfg, '123456'), isTrue);
    cfg['engine'] = 'performance';
    expect(usePerformance(cfg, '123456'), isFalse);
    cfg['pc_name'] = 'laptop';
    expect(usePerformance(cfg, '123456'), isTrue);
    expect(usePerformance(cfg, '123457'), isFalse);
    cfg['engine'] = 'standard';
    expect(usePerformance(cfg, '123456'), isFalse);
    expect(usePerformance({}, ''), isFalse);
  });
  test('save merges only edited keys and never overwrites malformed JSON',
      () async {
    final dir = await Directory.systemTemp.createTemp();
    addTearDown(() => dir.delete(recursive: true));
    final file = File('${dir.path}/config.json');
    await file.writeAsString('{"unrelated":3,"fps":60}');
    await SlateStore.writeFile(file, {'fps': 120});
    expect(await SlateStore.readFile(file), {'unrelated': 3, 'fps': 120});
    expect((await file.stat()).mode & 63, 0);
    await file.writeAsString('{');
    await expectLater(
        SlateStore.writeFile(file, {'fps': 90}), throwsFormatException);
    expect(await file.readAsString(), '{');
  });
  test('aligns unequal screens with a negative origin', () {
    final main = [-1920, 100, 1920, 1200], peer = [0, 0, 2304, 1440];
    expect(place(main, peer, 'left'), [-4224, 100]);
    expect(place(main, peer, 'right'), [0, 100]);
    expect(place(main, peer, 'above'), [-1920, -1340]);
    expect(place(main, peer, 'below'), [-1920, 1300]);
  });
  testWidgets('screen map preserves left and right positions', (tester) async {
    await tester.pumpWidget(const MaterialApp(
        home: Scaffold(
            body: ScreenMap([
      {
        'name': 'Left',
        'bbox': [-1920, 0, 1920, 1200],
        'me': true
      },
      {
        'name': 'Right',
        'bbox': [0, 0, 2304, 1440],
        'me': false
      },
    ]))));
    expect(tester.getCenter(find.text('Left')).dx,
        lessThan(tester.getCenter(find.text('Right')).dx));
  });
  testWidgets('compact desktop labels clear adjacent field borders',
      (tester) async {
    await tester.binding.setSurfaceSize(const Size(440, 700));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    await tester.pumpWidget(MaterialApp(
        theme: ThemeData(
            visualDensity: VisualDensity.compact,
            inputDecorationTheme: const InputDecorationTheme(
                isDense: true, border: OutlineInputBorder())),
        home: Scaffold(
            body: SlateSettings(
                read: () async => {'source_mon': 'HDMI-1'},
                kvm: (_) async => {'devices': []}))));
    await tester.pumpAndSettle();
    final fields = find.byType(InputDecorator);
    for (final (i, label) in [
      'Tablet position',
      'Source monitor (blank for primary)',
      'Virtual display scale'
    ].indexed) {
      final rect = tester.getRect(find.text(label));
      expect(rect.top - tester.getBottomLeft(fields.at(i)).dy,
          greaterThanOrEqualTo(12));
      expect(tester.getTopLeft(fields.at(i + 1)).dy - rect.bottom,
          greaterThanOrEqualTo(4));
    }
  });

  testWidgets('Linux tab loads display and input controls', (tester) async {
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: SlateSettings(
                read: () async => {}, kvm: (_) async => {'devices': []}))));
    await tester.pump();
    expect(find.text('Display & placement'), findsOneWidget);
    await tester.ensureVisible(find.text('1280 × 800'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('1280 × 800'));
    await tester.pump();
    expect(find.text('1280'), findsOneWidget);
    expect(find.text('800'), findsOneWidget);
    expect(find.text('S Pen'), findsOneWidget);
    expect(find.text('Forward input'), findsOneWidget);
  });
}
