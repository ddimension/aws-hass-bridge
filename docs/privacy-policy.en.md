# Privacy Policy for the Alexa skill "{{SKILL_NAME}}"

Last updated: {{DATE}}

Template for operators of aws-hass-bridge. Replace the `{{...}}` placeholders, publish the page under an https
URL and set it as `privacy_policy_url` (Amazon requires one for skills with account linking before a beta test
can start). Written with the EU General Data Protection Regulation (GDPR) in mind. This is not legal advice.

---

## Controller
{{NAME}}, {{ADDRESS}}, e-mail: {{EMAIL}}

## Purpose of the skill
This is a private smart home skill for a single household. It is not publicly available and is used only by
household members whom the operator has explicitly invited. It forwards voice commands for enabled devices to the
household's home automation system (Home Assistant) and reports device states back to Alexa.

## Legal basis
Processing is necessary to provide the skill you asked to use (Art. 6(1)(b) GDPR) and is in the operator's
legitimate interest in running and troubleshooting the household's home automation (Art. 6(1)(f) GDPR).

## Data we process
- **Amazon account identifier** (`user_id`): when you link your account via Login with Amazon, the skill requests
  only this identifier, not your name or e-mail address. It is used to match the request to a household member
  and to reject accounts that were not invited.
- **Access tokens** issued by Amazon for account linking and for sending state updates to Alexa.
- **Device data** for the enabled devices: names, capabilities and states (for example on/off, temperature,
  motion detected), and the commands sent to these devices through Alexa.
- **Logs**: time, type of command, device and result, for troubleshooting. The skill does not receive voice
  recordings; those are processed by Amazon only.

## Where the data is processed
In the operator's Amazon Web Services account in the {{AWS_REGION}} region (AWS Lambda, AWS IoT Core,
Amazon DynamoDB, AWS Systems Manager, Amazon CloudWatch) and in the household's home automation system. Amazon's
services (Alexa, Login with Amazon) are used to communicate with Alexa. Data is not transferred outside the EU by
the operator; for Amazon's own processing, see Amazon's privacy notice.

## Retention
- Mapping of an access token to a household member: at most 1 hour.
- Responses to individual commands: at most 5 minutes.
- Last state of each device and the device list: as long as the device is enabled for the skill.
- Permission to send state updates: until the skill is disabled.
- Logs: {{LOG_RETENTION_DAYS}} days.

## Sharing
No data is shared with or sold to third parties, and no data is used for advertising or analytics. Amazon
receives the data that Alexa needs to work.

## Your rights
You can disable the skill in the Alexa app at any time; this ends the account linking and the stored permission is
no longer used. Under the GDPR you have the right to access, rectify and erase your data, to restrict or object to
processing, and to data portability. To exercise these rights, contact the controller. You also have the right to
lodge a complaint with a data protection supervisory authority.
