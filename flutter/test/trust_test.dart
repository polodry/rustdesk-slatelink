import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/slatelink/settings.dart';

void main() {
  testWidgets('host sees a saved grant and explicitly revokes it',
      (tester) async {
    final devices = ['abcd1234abcd1234abcd1234abcd1234'];
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: TrustedDevices(request: (command) async {
      if (command['action'] == 'revoke') {
        devices.remove(command['id']);
        return {'ok': true};
      }
      return {
        'ok': true,
        'devices': [...devices]
      };
    }))));
    await tester.tap(find.text('Manage SlateLink access'));
    await tester.pumpAndSettle();
    expect(find.textContaining('abcd1234'), findsOneWidget);
    await tester.tap(find.text('Revoke'));
    await tester.pumpAndSettle();
    expect(devices, isNotEmpty);
    await tester.tap(find.text('Revoke access'));
    await tester.pumpAndSettle();
    expect(find.text('No saved SlateLink grants'), findsOneWidget);
  });
}
