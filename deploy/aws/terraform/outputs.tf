# S7-Step2 / Phase 8.1: Terraform outputs.

output "instance_id" {
  description = "EC2 instance ID — use in aws ssm start-session --target"
  value       = aws_instance.tv_app.id
}

output "elastic_ip" {
  description = "The KEPT fixed public address while enable_eip=true. With attach_eip=false the server is NOT on it: it has a random address that changes at each start (Quote 68 step 3). Deliberately not that random address: an output that changed daily would make every scheduled plan show a change, apply, and send a message."
  value       = var.enable_eip ? aws_eip.tv_app[0].public_ip : aws_instance.tv_app.public_ip
}

output "vpc_id" {
  description = "VPC ID for troubleshooting"
  value       = aws_vpc.dlt.id
}

output "sns_topic_arn" {
  description = "SNS topic ARN for CloudWatch alarm targets"
  value       = aws_sns_topic.tv_alerts.arn
}

output "log_group_name" {
  description = "CloudWatch log group for systemd journal + app logs"
  value       = aws_cloudwatch_log_group.tv_app.name
}

output "cold_bucket_name" {
  description = "S3 cold-storage bucket for tick archival"
  value       = aws_s3_bucket.tv_cold.id
}

output "ssh_command" {
  description = "One-liner to SSH in while the fixed address is attached (attach_eip=true); otherwise use ssm_session_command"
  value       = "ssh -i ~/.ssh/${var.key_name}.pem ec2-user@${var.enable_eip ? aws_eip.tv_app[0].public_ip : aws_instance.tv_app.public_ip}"
}

output "ssm_session_command" {
  description = "One-liner to open a Session Manager shell (no SSH key needed)"
  value       = "aws ssm start-session --region ${var.aws_region} --target ${aws_instance.tv_app.id}"
}

# output "dashboard_url" REMOVED 2026-11-11 with the CloudWatch operator
# dashboard (operator Quote 53, card "Delete the CloudWatch dashboard";
# reverses Quote 37's "dashboard KEPT"). The operator portal and Telegram stay.

output "portal_git_sha" {
  description = "B9 deploy provenance: git SHA of the repo tree this terraform state was last applied from (CI-set; \"unknown\" for local applies)"
  value       = var.portal_git_sha
}

output "binary_git_sha_ssm_param" {
  description = "B9 deploy provenance: SSM param holding the git SHA of the last successfully deployed binary (written by deploy-aws.yml after a verified swap)"
  value       = "/tickvault/${var.environment}/deploy/binary-git-sha"
}

output "brutex_readonly_role_arn" {
  description = "Owner Quote 60: the read-only role Brutex switches into from the owner's Mac login (role_arn in the [profile brutex] of ~/.aws/config)"
  value       = aws_iam_role.brutex_readonly.arn
}
