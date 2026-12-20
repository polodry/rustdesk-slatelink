import 'package:uuid/uuid.dart';
import '../generated_bridge.dart' if (dart.library.html) '../web/bridge.dart';
import '../models/platform_model.dart';
import '../slatelink/enrollment.dart';

/// Keep the opaque RustDesk token within the native-session adapter.
class PairingTransfer implements InvitationTransfer {
  PairingTransfer(this.desktop);
  final UuidValue desktop;
  final sid = const Uuid().v4obj();

  @override
  Stream<String>? open(String id) {
    final token = bind.sessionGetConnToken(sessionId: desktop);
    if (token == null || token.isEmpty) return null;
    final error = bind.sessionAddSync(
      sessionId: sid,
      id: id,
      isFileTransfer: true,
      isViewCamera: false,
      isPortForward: false,
      isRdp: false,
      isTerminal: false,
      switchUuid: '',
      forceRelay: false,
      password: '',
      isSharedPassword: false,
      connToken: token,
      loginMethod: '',
    );
    if (error.isNotEmpty) return null;
    return bind
        .sessionStart(sessionId: sid, id: id)
        .where((e) => e is EventToUI_Event)
        .map((e) => (e as EventToUI_Event).field0);
  }

  @override
  Future<void> download(int job, String path, String target) =>
      bind.sessionSendFiles(
          sessionId: sid,
          actId: job,
          fileNum: 0,
          isDir: false,
          path: path,
          to: target,
          includeHidden: false,
          isRemote: true);

  @override
  Future<void> close() => bind.sessionClose(sessionId: sid);
}
