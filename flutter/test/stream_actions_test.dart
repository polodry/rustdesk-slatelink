import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/slatelink/profiles.dart';
import 'package:flutter_hbb/slatelink/store.dart';

void main() {
  const pc = {'pc_name': 'fedora', 'rustdesk_id': '123456789'};
  testWidgets(
      'locked PC requires consent before switching from SlateLink to RustDesk',
      (tester) async {
    final connected = <String>[];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(
        SlateStore.channel, (call) async => 'locked');
    addTearDown(
        () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: StreamActions(pc: pc, connect: connected.add))));
    await tester.tap(find.text('SlateLink'));
    await tester.pumpAndSettle();
    expect(connected, isEmpty);
    expect(find.textContaining('locked'), findsOneWidget);
    await tester.tap(find.text('Use RustDesk'));
    await tester.pumpAndSettle();
    expect(connected, ['123456789']);
    expect(SlateStore.takeAuto('123456789'), isNull);
  });

  testWidgets('remember the selected engine only on the matching PC',
      (tester) async {
    final prefs = <String, dynamic>{};
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
      if (call.method == 'save') {
        prefs.addAll(Map<String, dynamic>.from(call.arguments));
      }
      return prefs;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
    Future<void> show(Config device) async {
      await tester.pumpWidget(MaterialApp(
          home: Scaffold(
              body: StreamActions(
                  key: UniqueKey(), pc: device, connect: (_) {}))));
      await tester.pumpAndSettle();
    }

    await show(pc);
    await tester.tap(find.text('RustDesk'));
    await tester.pumpAndSettle();
    await show({'rustdesk_id': '987654321', 'pc_name': 'fedora'});
    expect(find.widgetWithText(FilledButton, 'Auto'), findsOneWidget);
    await show(pc);
    expect(find.widgetWithText(FilledButton, 'RustDesk'), findsOneWidget);
  });

  testWidgets("tapping a card uses its saved engine", (tester) async {
    final connected = <String>[];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
      if (call.method == "read") {
        await Future.delayed(const Duration(milliseconds: 50));
        return {"stream_modes": r'{"[\"123456789\",\"fedora\"]":"standard"}'};
      }
      return null;
    });
    addTearDown(
        () => messenger.setMockMethodCallHandler(SlateStore.channel, null));
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: StreamActions(
      pc: pc,
      connect: connected.add,
      header: const Text("fedora"),
    ))));
    await tester.tap(find.text("fedora"));
    await tester.pump(const Duration(milliseconds: 150));
    await tester.pumpAndSettle();
    expect(connected, ["123456789"]);
    expect(SlateStore.takeAuto("123456789"), isNull);
  });

  testWidgets('an abandoned Auto request cannot affect a later ordinary login',
      (tester) async {
    SlateStore.nextAuto = {...pc, 'engine': 'auto'};
    await tester.pump(const Duration(seconds: 31));
    expect(SlateStore.takeAuto('123456789'), isNull);
  });

  testWidgets(
      'Auto starts a verified nearby PC without needing the public server',
      (tester) async {
    final connected = <String>[];
    var live = false;
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SlateStore.channel, (call) async {
      switch (call.method) {
        case 'read':
          return <String, dynamic>{};
        case 'prepare':
          return call.arguments['engine'] == 'auto' ? 'ready' : 'unpaired';
        case 'start':
          live = true;
          return false;
        default:
          return null;
      }
    });
    addTearDown(() {
      SlateStore.nextAuto = null;
      messenger.setMockMethodCallHandler(SlateStore.channel, null);
    });
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: StreamActions(pc: pc, connect: connected.add))));
    await tester.tap(find.text('Auto'));
    await tester.pumpAndSettle();
    expect(live, isTrue);
    expect(connected, isEmpty);
  });
}
