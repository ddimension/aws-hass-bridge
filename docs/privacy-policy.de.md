# Datenschutzerklärung für den Alexa-Skill „{{SKILL_NAME}}“

Stand: {{DATE}}

Template for operators of aws-hass-bridge. Replace the `{{...}}` placeholders, publish the page under an https
URL and set it as `privacy_policy_url` (Amazon requires one for skills with account linking before a beta test
can start). This is not legal advice.

---

## Verantwortlicher
{{NAME}}, {{ADDRESS}}, E-Mail: {{EMAIL}}

## Zweck des Skills
Der Skill ist ein privater Smart-Home-Skill für einen einzelnen Haushalt. Er ist nicht öffentlich verfügbar und
wird nur von Mitgliedern des Haushalts genutzt, die der Betreiber ausdrücklich eingeladen hat. Er leitet
Sprachbefehle für freigegebene Geräte an die Hausautomation (Home Assistant) des Haushalts weiter und meldet
Gerätezustände an Alexa zurück.

## Welche Daten verarbeitet werden
- **Amazon-Kontokennung** (`user_id`): Bei der Kontoverknüpfung über „Login with Amazon“ wird nur diese
  Kennung abgefragt, nicht Name oder E-Mail-Adresse. Sie dient dazu, die anfragende Person einer Person des
  Haushalts zuzuordnen und nicht eingeladene Konten abzuweisen.
- **Zugangstokens** von Amazon für die Kontoverknüpfung und für Zustandsmeldungen an Alexa.
- **Gerätedaten** der freigegebenen Geräte: Namen, Fähigkeiten und Zustände (z. B. ein/aus, Temperatur,
  Bewegung erkannt) sowie die Befehle, die per Alexa an diese Geräte gehen.
- **Protokolle**: Zeitpunkt, Art des Befehls, Gerät und Ergebnis, zur Fehlersuche. Sprachaufnahmen erhält der
  Skill nicht; die verarbeitet ausschließlich Amazon.

## Wo die Daten verarbeitet werden
In einem AWS-Konto des Betreibers in der Region {{AWS_REGION}} (Amazon Web Services: AWS Lambda, AWS IoT Core,
Amazon DynamoDB, AWS Systems Manager, Amazon CloudWatch) und in der Hausautomation des Haushalts. Für die
Kommunikation mit Alexa werden die Dienste von Amazon (Alexa, Login with Amazon) genutzt.

## Speicherdauer
- Zuordnung von Zugangstoken zu Person: höchstens 1 Stunde.
- Antworten auf einzelne Befehle: höchstens 5 Minuten.
- Letzter Zustand je Gerät und die Geräteliste: solange das Gerät freigegeben ist.
- Berechtigung für Zustandsmeldungen: bis der Skill deaktiviert wird.
- Protokolle: {{LOG_RETENTION_DAYS}} Tage.

## Weitergabe
Es werden keine Daten an Dritte weitergegeben oder verkauft und keine Daten zu Werbe- oder Analysezwecken
verwendet. Amazon erhält die Daten, die für die Funktion von Alexa nötig sind.

## Deine Rechte
Du kannst den Skill jederzeit in der Alexa-App deaktivieren; damit endet die Kontoverknüpfung, und die
gespeicherte Berechtigung wird nicht mehr genutzt. Auskunft, Berichtigung oder Löschung deiner Daten kannst du
formlos beim Verantwortlichen anfordern.
